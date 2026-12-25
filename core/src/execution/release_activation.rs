//! Switching a project to the release-branch flow: create the
//! integration branch from a source branch, point the roster row and the git config at it, and
//! seed the postgate for the new target. Nothing here runs at startup; the owner command
//! `--release-activate` (`release_cli.rs`) calls it, on a quiet project.

use std::path::Path;
use std::time::Instant;

use sqlx::SqlitePool;

use crate::execution::git_exec;
use crate::execution::vcs::{Branch, Op};

/// What an activation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    /// Every effect of spec section 6 is in place. `rerouted` parked requests that targeted the
    /// release branch now target the integration branch.
    Activated { rerouted: u64 },
    /// The release branch was not an ancestor of the source, so the queue was asked (request id)
    /// to merge it into the source first. Nothing else was written; run the activation again once
    /// that request has landed.
    MergeQueued(i64),
    /// The project already lands on `integration`; nothing was written.
    AlreadyActive,
}

/// Activates the release flow for `project_id`: `release` stays the promoted branch and
/// `integration` becomes the landing target, born from the tip of `source`. Every precondition is measured before anything is
/// written, so a refusal leaves the repository and the database untouched.
pub async fn activate_release(
    pool: &SqlitePool,
    project_id: &str,
    root: &Path,
    release: &str,
    integration: &str,
    source: &str,
) -> Result<Activation, String> {
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;

    // The rules must name this very branch as the release branch; anything else is refused before
    // a single write.
    let rules = crate::project::rules::autopilot(project_id).map_err(|e| e.to_string())?;
    match rules.release_branch() {
        None => {
            return Err(format!(
                "`release_branch` is not set in the rules of {project_id}; set it to `{release}` first"
            ));
        }
        Some(configured) if configured != release => {
            return Err(format!(
                "the rules of {project_id} name `{configured}` as the release branch, not `{release}`"
            ));
        }
        Some(_) => {}
    }

    if release == integration.trim() {
        return Err(format!(
            "release_branch must differ from the integration branch (both are `{release}`)"
        ));
    }

    // A repeat of a finished activation must not reset the postgate history.
    if is_active(pool, project_id, root, release, integration, deadline).await? {
        return Ok(Activation::AlreadyActive);
    }

    // Only work whose stored target literally names a branch this activation touches matters.
    // Whatever resolves the integration branch when it lands (`land::integration_branch`) follows
    // the switch by itself.
    //
    // A request stores its target in `args`, resolved at admission. One git may be working on
    // (`running`, `awaiting_gate`) blocks: startup recovery asks whether it landed on the stored
    // target. A `queued` one into `source` blocks too, or the integration branch born from that tip
    // would miss it (this includes the merge this function queues). A `queued` one into the release
    // branch does not: nothing runs it while the daemon is stopped, and `reroute_parked` moves it.
    let busy_requests: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM vcs_requests
         WHERE project_id = ?1 AND status IN ('queued', 'running', 'awaiting_gate')
           AND ((op IN ('merge', 'revert') AND json_extract(args, '$.target') IN (?2, ?3)
                 AND NOT (status = 'queued' AND json_extract(args, '$.target') = ?2))
             OR (op = 'rebase' AND json_extract(args, '$.branch') = ?2))",
    )
    .bind(project_id)
    .bind(release)
    .bind(source)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if busy_requests > 0 {
        return Err(format!(
            "{busy_requests} request(s) of {project_id} into `{release}` or `{source}` are still \
             in flight; wait for them to settle"
        ));
    }
    // A worktree stores no land target (a run names or resolves one when it lands). Only a
    // checkout of the release branch itself commits straight onto it.
    let live_worktrees: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM worktrees
         WHERE project_id = ? AND removed_at IS NULL AND branch = ?",
    )
    .bind(project_id)
    .bind(release)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if live_worktrees > 0 {
        return Err(format!(
            "{live_worktrees} run worktree(s) of {project_id} are still live on `{release}`; \
             wait for the runs to finish"
        ));
    }

    // A tree stores no land target either: `land` is only "hold" or "integration", resolved when
    // it lands. The literal one is a feature branch that is the release branch (its nodes merge
    // into it); a landing already filed against the release branch is rerouted with the rest.
    let open_trees: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_jobs
         WHERE project_id = ? AND state != 'finished' AND feature_branch = ?",
    )
    .bind(project_id)
    .bind(release)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if open_trees > 0 {
        return Err(format!(
            "{open_trees} open tree(s) of {project_id} are built on `{release}`; \
             wait for them to finish"
        ));
    }

    // No postgate verify in flight and no red being handled.
    let gate_busy: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM postgate_state
         WHERE project_id = ? AND (running_sha IS NOT NULL OR red_phase IS NOT NULL)",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if gate_busy > 0 {
        return Err(format!(
            "the postgate of {project_id} is running or handling a red; wait for it to settle"
        ));
    }

    // Git facts.
    let release_exists = git_exec::branch_exists(root, release, deadline).await?;
    let source_exists = git_exec::branch_exists(root, source, deadline).await?;
    if !source_exists {
        return Err(format!("the source branch `{source}` does not exist"));
    }
    // An integration branch left by a partial earlier activation is accepted only when it still
    // sits exactly on the source tip; at any other sha it is refused.
    let integration_exists = git_exec::branch_exists(root, integration, deadline).await?;
    if integration_exists {
        let integration_tip = branch_tip(root, integration, deadline).await?;
        let source_tip = branch_tip(root, source, deadline).await?;
        if integration_tip != source_tip {
            return Err(format!(
                "integration branch `{integration}` already exists at another commit than `{source}`"
            ));
        }
    }
    let release_is_ancestor =
        release_exists && git_exec::is_ancestor(root, release, source, deadline).await?;
    // A release branch the source has not absorbed is merged into the source by the queue first (spec
    // section 6, step 1); every other precondition is still measured before that request is made.
    let needs_merge = release_exists && !integration_exists && !release_is_ancestor;
    // A squash landing absorbs the work without making `release` an ancestor, and promotion
    // fast-forwards `release`: merging it again would change nothing.
    if needs_merge && git_exec::is_landed(root, release, source, deadline).await? {
        return Err(format!(
            "`{release}` already landed on `{source}` as a squash commit, so it is not an \
             ancestor and could never be fast-forwarded; join the two histories by hand first"
        ));
    }
    // The integration branch is about to be born from the source, so it counts as existing here.
    crate::config::release_activation_preconditions(
        &rules,
        integration,
        release_exists,
        source_exists,
        release_is_ancestor || needs_merge,
    )?;
    if needs_merge {
        let op = Op::Merge {
            source: Branch::new(release)?,
            target: Branch::new(source)?,
        };
        let id = sqlx::query(
            "INSERT INTO vcs_requests (op, args, project_id, project_root, origin, status, created_at)
             VALUES (?, ?, ?, ?, 'daemon', 'queued', ?)",
        )
        .bind(op.kind())
        .bind(op.to_args())
        .bind(project_id)
        .bind(root.to_string_lossy().into_owned())
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?
        .last_insert_rowid();
        return Ok(Activation::MergeQueued(id));
    }

    // Seed facts, read before any write: the release tip, and whether it is known green.
    let spec = format!("refs/heads/{release}");
    let tip = git_exec::run_git(
        root,
        &[
            std::ffi::OsStr::new("rev-parse"),
            std::ffi::OsStr::new("--verify"),
            std::ffi::OsStr::new(&spec),
        ],
        deadline.saturating_duration_since(Instant::now()),
    )
    .await?;
    let release_tip = tip.stdout.trim().to_owned();
    if !tip.succeeded() || release_tip.is_empty() {
        return Err(format!("could not read the tip of `{release}`"));
    }
    let release_green = crate::verify::postgate::load(pool, project_id)
        .await
        .map_err(|e| e.to_string())?
        .is_some_and(|state| state.is_green(&release_tip));

    // Effects.
    if !integration_exists {
        let created = git_exec::run_git(
            root,
            &[
                std::ffi::OsStr::new("branch"),
                std::ffi::OsStr::new(integration),
                std::ffi::OsStr::new(source),
            ],
            deadline.saturating_duration_since(Instant::now()),
        )
        .await?;
        if !created.succeeded() {
            return Err(format!(
                "could not create `{integration}` from `{source}`: {}",
                created.output_tail.trim()
            ));
        }
    }
    // Rows a later success already answers are matched by identical `args` or target, so they are
    // settled while those still agree; a settled row is history and is not rerouted.
    crate::execution::vcs::settle_by_record(pool)
        .await
        .map_err(|e| e.to_string())?;
    // One transaction: the column never names the integration branch while a parked request still
    // names the release branch, which `land` would refuse for good.
    let mut tx = crate::storage::begin_write(pool)
        .await
        .map_err(|e| e.to_string())?;
    let rerouted = reroute_parked(&mut tx, project_id, release, integration).await?;
    sqlx::query("UPDATE autopilot_state SET integration_branch = ? WHERE project_id = ?")
        .bind(integration)
        .bind(project_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    git_exec::set_integration_config(root, integration, deadline).await?;
    git_exec::set_release_config(root, release, deadline).await?;

    // Reset every per-target field of the row: nothing of the old target's history carries over.
    sqlx::query(
        "INSERT INTO postgate_state (project_id, target) VALUES (?, ?)
         ON CONFLICT(project_id) DO UPDATE SET
             target = excluded.target, last_green_sha = NULL, last_attempted_sha = NULL,
             covered_sha = NULL, running_sha = NULL, running_request_id = NULL,
             running_started_at = NULL, last_started_at = NULL,
             red_groups = '[]', red_since_sha = NULL,
             red_phase = NULL, red_sha = NULL, red_base_sha = NULL, probe_sha = NULL,
             probe_request_id = NULL, probes = '[]', reported_sha = NULL, culprit_sha = NULL,
             candidates = '[]', also_suspect = '[]',
             revert_merge_sha = NULL, revert_request_id = NULL, revert_sha = NULL,
             fix_branch = NULL, fix_run_id = NULL, held_note = NULL, unmeasured_runs = 0,
             updated_at = CURRENT_TIMESTAMP",
    )
    .bind(project_id)
    .bind(integration)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    if release_green {
        // Only a release tip known green seeds the new target.
        crate::verify::postgate::mark_covered(pool, project_id, integration, &release_tip)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE postgate_state SET running_sha = NULL, running_request_id = NULL,
                 running_started_at = NULL WHERE project_id = ?",
        )
        .bind(project_id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(Activation::Activated { rerouted })
}

/// Points every parked or waiting merge and revert of `project_id` that targets `release` at
/// `integration`, and returns how many. The integration branch contains the release tip at this
/// moment, so each request means what it meant. `running` and `awaiting_gate` rows are refused
/// before this, and terminal or settled rows are history.
async fn reroute_parked(
    tx: &mut sqlx::SqliteConnection,
    project_id: &str,
    release: &str,
    integration: &str,
) -> Result<u64, String> {
    let new_target = Branch::new(integration)?;
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, op, args FROM vcs_requests
         WHERE project_id = ? AND settled_at IS NULL AND op IN ('merge', 'revert')
           AND status IN ('queued', 'awaiting_approval', 'awaiting_owner', 'escalated', 'blocked')",
    )
    .bind(project_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut rerouted = 0;
    for (id, kind, args) in rows {
        // A payload that does not parse can never execute, so it does not hold the activation.
        let Ok(mut op) = Op::from_stored(&kind, &args) else {
            continue;
        };
        let (Op::Merge { target, .. } | Op::Revert { target, .. }) = &mut op else {
            continue;
        };
        if target.as_str() != release {
            continue;
        }
        *target = new_target.clone();
        sqlx::query("UPDATE vcs_requests SET args = ? WHERE id = ?")
            .bind(op.to_args())
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        rerouted += 1;
    }
    Ok(rerouted)
}

/// Reverses an activation (spec section 6, "Reversão"): the roster column and the integration
/// config key go back to `release`, `nucleos.releaseBranch` is unset, and the postgate row targets
/// `release` again with its history cleared. The `release_branch` rule is the owner's to delete in
/// the rules document. The integration branch stays as a harmless branch. Refuses while requests
/// or a gate are in flight, like the activation.
pub async fn deactivate_release(
    pool: &SqlitePool,
    project_id: &str,
    root: &Path,
    release: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
    let busy: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM vcs_requests
                 WHERE project_id = ?1 AND status IN ('queued', 'running', 'awaiting_gate'))
              + (SELECT COUNT(*) FROM postgate_state
                 WHERE project_id = ?1 AND (running_sha IS NOT NULL OR red_phase IS NOT NULL))",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if busy > 0 {
        return Err(format!(
            "requests or the postgate of {project_id} are still in flight; wait for them to settle"
        ));
    }
    if !git_exec::branch_exists(root, release, deadline).await? {
        return Err(format!("release branch `{release}` does not exist"));
    }
    sqlx::query("UPDATE autopilot_state SET integration_branch = ? WHERE project_id = ?")
        .bind(release)
        .bind(project_id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    git_exec::set_integration_config(root, release, deadline).await?;
    let unset = git_exec::run_git(
        root,
        &[
            std::ffi::OsStr::new("config"),
            std::ffi::OsStr::new("--local"),
            std::ffi::OsStr::new("--unset"),
            std::ffi::OsStr::new("nucleos.releaseBranch"),
        ],
        deadline.saturating_duration_since(Instant::now()),
    )
    .await?;
    // Exit 5 is "the key was not set", which is already the wanted state.
    if !unset.succeeded() && unset.exit_code != Some(5) {
        return Err(format!(
            "could not clear the release branch config: {}",
            unset.output_tail.trim()
        ));
    }
    sqlx::query(
        "UPDATE postgate_state SET target = ?, last_green_sha = NULL, last_attempted_sha = NULL,
             covered_sha = NULL, red_groups = '[]', red_since_sha = NULL,
             updated_at = CURRENT_TIMESTAMP WHERE project_id = ?",
    )
    .bind(release)
    .bind(project_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Whether every effect of an activation is already in place: the roster column, both config keys
/// and the postgate target. A partial earlier activation answers no and is redone.
async fn is_active(
    pool: &SqlitePool,
    project_id: &str,
    root: &Path,
    release: &str,
    integration: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let recorded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM autopilot_state a
         JOIN postgate_state p ON p.project_id = a.project_id
         WHERE a.project_id = ?1 AND a.integration_branch = ?2 AND p.target = ?2",
    )
    .bind(project_id)
    .bind(integration)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if recorded == 0 || !git_exec::branch_exists(root, integration, deadline).await? {
        return Ok(false);
    }
    for (key, wanted) in [
        ("nucleos.integrationBranch", integration),
        ("nucleos.releaseBranch", release),
    ] {
        let read = git_exec::run_git(
            root,
            &[
                std::ffi::OsStr::new("config"),
                std::ffi::OsStr::new("--local"),
                std::ffi::OsStr::new("--get"),
                std::ffi::OsStr::new(key),
            ],
            deadline.saturating_duration_since(Instant::now()),
        )
        .await?;
        if !read.succeeded() || read.stdout.trim() != wanted {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The commit a local branch points at.
async fn branch_tip(root: &Path, branch: &str, deadline: Instant) -> Result<String, String> {
    let spec = format!("refs/heads/{branch}");
    let out = git_exec::run_git(
        root,
        &[
            std::ffi::OsStr::new("rev-parse"),
            std::ffi::OsStr::new("--verify"),
            std::ffi::OsStr::new(&spec),
        ],
        deadline.saturating_duration_since(Instant::now()),
    )
    .await?;
    let sha = out.stdout.trim().to_owned();
    if !out.succeeded() || sha.is_empty() {
        return Err(format!("could not read the tip of `{branch}`"));
    }
    Ok(sha)
}

#[cfg(test)]
mod tests {
    // The rules gate (`Home::new`) is a process-wide guard held across awaits on purpose, like the
    // land.rs tests that publish rules.
    #![allow(clippy::await_holding_lock)]

    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const LOTE: &str = "land/lote1-1111";

    fn git_in(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start")
            .success()
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    fn sha_of(repo: &Path, revision: &str) -> String {
        crate::execution::git_exec::tests::sha_of(repo, revision)
    }

    fn commit_file(repo: &Path, name: &str) {
        std::fs::write(repo.join(name), format!("{name}\n")).expect("write a file");
        assert!(git_in(repo, &["add", "-A"]));
        assert!(git_in(repo, &["commit", "-q", "-m", name]));
    }

    /// `master` (the seed commit) and `land/lote1-1111` one commit ahead of it, standing on
    /// `master`. With `master_moved`, `master` gets a commit the lote does not have, so master is
    /// no longer an ancestor of the lote.
    fn repo_with_lote(prefix: &str, master_moved: bool) -> (tempfile::TempDir, PathBuf) {
        let container = crate::execution::git_exec::testkit::space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&repo);
        assert!(git_in(&repo, &["branch", "-M", "master"]));
        assert!(git_in(&repo, &["checkout", "-q", "-b", LOTE]));
        commit_file(&repo, "lote.txt");
        assert!(git_in(&repo, &["checkout", "-q", "master"]));
        if master_moved {
            commit_file(&repo, "master-only.txt");
        }
        (container, repo)
    }

    async fn test_pool() -> sqlx::SqlitePool {
        // Same rules-gate dance as the land.rs tests: shared hold first, `Home::new` upgrades it.
        crate::project::rules::testing::hold_shared();
        crate::testdb::fresh_pool().await
    }

    async fn seed_project(pool: &sqlx::SqlitePool, project_id: &str, root: &Path) {
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES (?, 'active', ?, 'master')",
        )
        .bind(project_id)
        .bind(root.to_string_lossy().into_owned())
        .execute(pool)
        .await
        .expect("seed the project's roster row");
    }

    /// Publishes the rules every activation precondition needs (gate on, a gate command, the release
    /// branch). The returned `Home` keeps the settings snapshot held for the test.
    fn publish_release_rules(project_id: &str) -> crate::project::rules::testing::Home {
        let home = crate::project::rules::testing::Home::new();
        crate::project::rules::testing::publish_rules(
            project_id,
            "gate_after_land: true\ngate_command: gate\nrelease_branch: master\n",
        );
        home
    }

    async fn queue_request(
        pool: &sqlx::SqlitePool,
        project_id: &str,
        root: &Path,
        status: &str,
        target: &str,
    ) -> i64 {
        let op = crate::execution::vcs::Op::Merge {
            source: "feat/x".into(),
            target: target.into(),
        };
        sqlx::query(
            "INSERT INTO vcs_requests (op, args, project_id, project_root, origin, status, created_at)
             VALUES ('merge', ?, ?, ?, 'daemon', ?, '2026-11-11 00:00:00')",
        )
        .bind(op.to_args())
        .bind(project_id)
        .bind(root.to_string_lossy().into_owned())
        .bind(status)
        .execute(pool)
        .await
        .expect("insert a vcs request")
        .last_insert_rowid()
    }

    async fn open_tree(
        pool: &sqlx::SqlitePool,
        project_id: &str,
        feature_branch: &str,
        manifest: &str,
    ) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state, manifest, created_at, updated_at)
             VALUES ('t1', 'n1', ?, ?, 'g', 'running', ?, '2026-11-11', '2026-11-11')",
        )
        .bind(project_id)
        .bind(feature_branch)
        .bind(manifest)
        .execute(pool)
        .await
        .expect("insert an open tree");
    }

    async fn live_worktree(pool: &sqlx::SqlitePool, project_id: &str, root: &Path, branch: &str) {
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch, created_at)
             VALUES ('run', 7, ?, ?, ?, ?, '2026-11-11 00:00:00')",
        )
        .bind(project_id)
        .bind(root.to_string_lossy().into_owned())
        .bind(root.join("wt7").to_string_lossy().into_owned())
        .bind(branch)
        .execute(pool)
        .await
        .expect("insert a live run worktree");
    }

    async fn integration_column(pool: &sqlx::SqlitePool, project_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT integration_branch FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_one(pool)
            .await
            .expect("read the roster row")
    }

    #[tokio::test]
    async fn activation_creates_integration_from_the_lote_tip() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-tip-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        assert_eq!(sha_of(&repo, "integration"), sha_of(&repo, LOTE));
        assert_ne!(sha_of(&repo, "integration"), sha_of(&repo, "master"));
        // Activation creates the branch; it moves neither master nor the lote.
        assert!(git_in(
            &repo,
            &["merge-base", "--is-ancestor", "master", "integration"]
        ));
    }

    #[tokio::test]
    async fn activation_refuses_a_squash_landed_release_without_queueing_a_merge() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-squash-", true);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let tip = sha_of(&repo, "master");
        let message = git_exec::landing_message("land", &[], "master", &tip);
        assert!(git_in(&repo, &["checkout", "-q", LOTE]));
        assert!(git_in(&repo, &["merge", "-q", "--squash", "master"]));
        assert!(git_in(&repo, &["commit", "-q", "-m", &message]));

        let refusal = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect_err("a squashed release cannot be fast-forwarded");

        assert!(refusal.contains("squash commit"), "{refusal}");
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM vcs_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 0);
    }

    #[tokio::test]
    async fn activation_queues_a_merge_when_master_is_not_an_ancestor() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-anc-", true);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let master_before = sha_of(&repo, "master");

        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("the merge is queued, not refused");

        let Activation::MergeQueued(id) = outcome else {
            panic!("expected a queued merge, got {outcome:?}");
        };
        let (op, status): (String, String) =
            sqlx::query_as("SELECT op, status FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("the queued request");
        assert_eq!((op.as_str(), status.as_str()), ("merge", "queued"));
        // With that request in flight a second activation is refused.
        assert!(
            activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
                .await
                .is_err()
        );
        // Nothing else was written.
        assert!(!git_in(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
        ));
        assert_eq!(sha_of(&repo, "master"), master_before);
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
        assert_eq!(
            git_out(
                &repo,
                &["config", "--local", "--get", "nucleos.integrationBranch"]
            ),
            ""
        );
    }

    #[tokio::test]
    async fn activation_refuses_by_name_when_the_release_branch_is_missing() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-miss-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = crate::project::rules::testing::Home::new();
        crate::project::rules::testing::publish_rules(
            "alpha",
            "gate_after_land: true\ngate_command: gate\nrelease_branch: nothere\n",
        );
        let err = activate_release(&pool, "alpha", &repo, "nothere", "integration", LOTE)
            .await
            .unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[tokio::test]
    async fn deactivation_restores_the_release_branch_as_the_target() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-undo-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");
        assert_eq!(outcome, Activation::Activated { rerouted: 0 });

        deactivate_release(&pool, "alpha", &repo, "master")
            .await
            .expect("a quiet project can be reverted");

        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
        assert_eq!(
            git_out(
                &repo,
                &["config", "--local", "--get", "nucleos.integrationBranch"]
            ),
            "master"
        );
        assert_eq!(
            git_out(
                &repo,
                &["config", "--local", "--get", "nucleos.releaseBranch"]
            ),
            ""
        );
        let target: String =
            sqlx::query_scalar("SELECT target FROM postgate_state WHERE project_id = 'alpha'")
                .fetch_one(&pool)
                .await
                .expect("postgate row");
        assert_eq!(target, "master");
        assert!(git_in(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
        ));
    }

    #[tokio::test]
    async fn activation_refuses_with_requests_in_flight() {
        for status in ["running", "awaiting_gate"] {
            let pool = test_pool().await;
            let (_keep, repo) = repo_with_lote("rb-p5-queue-", false);
            seed_project(&pool, "alpha", &repo).await;
            let _home = publish_release_rules("alpha");
            queue_request(&pool, "alpha", &repo, status, "master").await;

            let result =
                activate_release(&pool, "alpha", &repo, "master", "integration", LOTE).await;

            assert!(
                result.is_err(),
                "a {status} request must refuse the activation"
            );
            assert!(
                !git_in(
                    &repo,
                    &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
                ),
                "no integration branch after a refusal ({status})"
            );
            assert_eq!(
                integration_column(&pool, "alpha").await.as_deref(),
                Some("master")
            );
        }
    }

    #[tokio::test]
    async fn activation_refuses_with_a_live_worktree_on_the_release_branch() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-run-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        live_worktree(&pool, "alpha", &repo, "master").await;

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .unwrap_err();

        assert!(err.contains("1 run worktree(s)"), "{err}");
        assert!(!git_in(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
        ));
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
    }

    #[tokio::test]
    async fn activation_ignores_work_that_resolves_its_target_at_land_time() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-follow-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        open_tree(&pool, "alpha", "feat/tree", r#"{"landing":"integration"}"#).await;
        live_worktree(&pool, "alpha", &repo, "run/7").await;
        queue_request(&pool, "alpha", &repo, "queued", "feat/tree").await;

        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("nothing names the release branch");

        assert_eq!(outcome, Activation::Activated { rerouted: 0 });
    }

    #[tokio::test]
    async fn activation_refuses_with_an_open_tree_on_the_release_branch() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-d8-tree-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        open_tree(&pool, "alpha", "master", "{}").await;

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .unwrap_err();

        assert!(err.contains("1 open tree(s)"), "{err}");
        assert!(!git_in(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
        ));
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
    }

    #[tokio::test]
    async fn activation_reroutes_a_tree_landing_escalated_against_the_release_branch() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-d8-esc-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let id = queue_request(&pool, "alpha", &repo, "escalated", "master").await;
        open_tree(
            &pool,
            "alpha",
            "feat/tree",
            &format!(r#"{{"land_id":{id}}}"#),
        )
        .await;

        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("the tree's landing is rerouted");

        assert_eq!(outcome, Activation::Activated { rerouted: 1 });
        assert_eq!(target_of(&pool, id).await, "integration");
    }

    async fn target_of(pool: &sqlx::SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT json_extract(args, '$.target') FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the request's target")
    }

    #[tokio::test]
    async fn activation_reroutes_parked_merges_into_the_release_branch() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-reroute-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let mut parked = Vec::new();
        for status in [
            "queued",
            "awaiting_approval",
            "awaiting_owner",
            "escalated",
            "blocked",
        ] {
            parked.push(queue_request(&pool, "alpha", &repo, status, "master").await);
        }
        let elsewhere = queue_request(&pool, "alpha", &repo, "escalated", "feat/tree").await;
        let finished = queue_request(&pool, "alpha", &repo, "failed", "master").await;
        let other_project = queue_request(&pool, "beta", &repo, "escalated", "master").await;

        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", "master")
            .await
            .expect("parked work is rerouted");

        assert_eq!(outcome, Activation::Activated { rerouted: 5 });
        for id in parked {
            assert_eq!(target_of(&pool, id).await, "integration");
        }
        assert_eq!(target_of(&pool, elsewhere).await, "feat/tree");
        assert_eq!(target_of(&pool, finished).await, "master");
        assert_eq!(target_of(&pool, other_project).await, "master");
        let again = activate_release(&pool, "alpha", &repo, "master", "integration", "master")
            .await
            .expect("an active project is left alone");
        assert_eq!(again, Activation::AlreadyActive);
    }

    #[tokio::test]
    async fn activation_refuses_a_running_merge_and_reroutes_nothing() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-reroute-run-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let running = queue_request(&pool, "alpha", &repo, "running", "master").await;
        let escalated = queue_request(&pool, "alpha", &repo, "escalated", "master").await;

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .unwrap_err();

        assert!(err.contains("still in flight"), "{err}");
        assert_eq!(target_of(&pool, running).await, "master");
        assert_eq!(target_of(&pool, escalated).await, "master");
    }

    #[tokio::test]
    async fn activation_refuses_each_precondition_by_name_and_writes_nothing() {
        // (rules, expected fragment of the message)
        let cases = [
            (
                "gate_command: gate\nrelease_branch: master\n",
                "gate_after_land",
            ),
            (
                "gate_after_land: true\nrelease_branch: master\n",
                "gate_command",
            ),
        ];
        for (rules, fragment) in cases {
            let pool = test_pool().await;
            let (_keep, repo) = repo_with_lote("rb-d8-pre-", false);
            seed_project(&pool, "alpha", &repo).await;
            let _home = crate::project::rules::testing::Home::new();
            crate::project::rules::testing::publish_rules("alpha", rules);

            let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
                .await
                .unwrap_err();

            assert!(err.contains(fragment), "{fragment}: {err}");
            assert!(!git_in(
                &repo,
                &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
            ));
            assert_eq!(
                integration_column(&pool, "alpha").await.as_deref(),
                Some("master")
            );
        }

        // release == integration.
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-d8-same-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let err = activate_release(&pool, "alpha", &repo, "master", "master", LOTE)
            .await
            .unwrap_err();
        assert!(err.contains("must differ"), "{err}");
    }

    #[tokio::test]
    async fn activation_refuses_when_integration_exists_and_release_is_not_its_ancestor() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-d8-div-", true);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        // A pre-existing integration branch on the lote tip does not contain the moved master.
        assert!(git_in(&repo, &["branch", "integration", LOTE]));

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .unwrap_err();

        assert!(err.contains("not an ancestor"), "{err}");
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
    }

    #[tokio::test]
    async fn activation_leaves_master_out_of_the_admitted_land_targets() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-d8-targets-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        sqlx::query(
            "INSERT INTO project_land_targets (project_id, branch, created_at) \
             VALUES ('alpha', 'master', datetime('now'))",
        )
        .execute(&pool)
        .await
        .expect("admit master as a land target");
        assert!(
            crate::project::policy::land_targets(&pool, "alpha")
                .await
                .is_empty()
        );

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        assert!(
            !crate::project::policy::land_targets(&pool, "alpha")
                .await
                .contains(&"master".to_owned())
        );
    }

    #[tokio::test]
    async fn activation_does_not_push_anything() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-d8-push-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        // Neither branch is queued for a push: the master push belongs to the promotion, and the
        // integration branch is never pushed by default.
        let pushes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM vcs_requests WHERE op IN ('push', 'push_sha')",
        )
        .fetch_one(&pool)
        .await
        .expect("count pushes");
        assert_eq!(pushes, 0);
    }

    #[tokio::test]
    async fn activation_sets_column_and_both_git_config_keys() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-cfg-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("integration")
        );
        assert_eq!(
            git_out(
                &repo,
                &["config", "--local", "--get", "nucleos.integrationBranch"]
            ),
            "integration"
        );
        assert_eq!(
            git_out(
                &repo,
                &["config", "--local", "--get", "nucleos.releaseBranch"]
            ),
            "master"
        );
    }

    #[tokio::test]
    async fn activation_refuses_without_a_release_branch_rule() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-norule-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = crate::project::rules::testing::Home::new();
        crate::project::rules::testing::publish_rules(
            "alpha",
            "gate_after_land: true\ngate_command: gate\n",
        );

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .unwrap_err();

        assert!(err.contains("release_branch"), "{err}");
        assert!(!git_in(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
        ));
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
    }

    #[tokio::test]
    async fn activation_refuses_when_the_rule_names_another_branch() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-otherrule-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = crate::project::rules::testing::Home::new();
        crate::project::rules::testing::publish_rules(
            "alpha",
            "gate_after_land: true\ngate_command: gate\nrelease_branch: main\n",
        );

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .unwrap_err();

        assert!(err.contains("main") && err.contains("master"), "{err}");
        assert!(!git_in(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
        ));
    }

    #[tokio::test]
    async fn activation_refuses_while_the_postgate_is_running() {
        for (column, seed) in [
            (
                "running_sha",
                "INSERT INTO postgate_state (project_id, target, running_sha) VALUES ('alpha', 'master', 'x')",
            ),
            (
                "red_phase",
                "INSERT INTO postgate_state (project_id, target, red_phase) VALUES ('alpha', 'master', 'x')",
            ),
        ] {
            let pool = test_pool().await;
            let (_keep, repo) = repo_with_lote("rb-p5-gate-", false);
            seed_project(&pool, "alpha", &repo).await;
            let _home = publish_release_rules("alpha");
            sqlx::query(seed)
                .execute(&pool)
                .await
                .expect("seed a busy postgate row");

            let result =
                activate_release(&pool, "alpha", &repo, "master", "integration", LOTE).await;

            assert!(result.is_err(), "{column} set must refuse the activation");
            assert!(!git_in(
                &repo,
                &["show-ref", "--verify", "--quiet", "refs/heads/integration"]
            ));
            assert_eq!(
                integration_column(&pool, "alpha").await.as_deref(),
                Some("master")
            );
        }
    }

    #[tokio::test]
    async fn activation_clears_the_old_targets_postgate_history() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-reset-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        sqlx::query(
            "INSERT INTO postgate_state
                 (project_id, target, red_sha, last_attempted_sha, covered_sha, last_green_sha)
             VALUES ('alpha', 'master', 'r1', 'a1', 'c1', 'g1')",
        )
        .execute(&pool)
        .await
        .expect("seed a master-era row");

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        type PostgateRow = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: PostgateRow = sqlx::query_as(
            "SELECT target, red_sha, last_attempted_sha, covered_sha, last_green_sha,
                    running_sha, red_phase
             FROM postgate_state WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .expect("read the postgate row");
        assert_eq!(row.0, "integration");
        assert_eq!(row.1, None);
        assert_eq!(row.2, None);
        assert_eq!(row.3, None);
        assert_eq!(row.4, None, "an unknown release tip is not seeded green");
        assert_eq!(row.5, None);
        assert_eq!(row.6, None);
    }

    #[tokio::test]
    async fn activation_resumes_when_integration_already_equals_the_lote_tip() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-resume-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        assert!(git_in(&repo, &["branch", "integration", LOTE]));

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("an integration branch on the lote tip is accepted");

        assert_eq!(sha_of(&repo, "integration"), sha_of(&repo, LOTE));
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("integration")
        );

        // At any other commit it is still refused.
        let pool = test_pool().await;
        let (_keep2, repo2) = repo_with_lote("rb-p5-resume2-", false);
        seed_project(&pool, "beta", &repo2).await;
        crate::project::rules::testing::publish_rules(
            "beta",
            "gate_after_land: true\ngate_command: gate\nrelease_branch: master\n",
        );
        assert!(git_in(&repo2, &["branch", "integration", "master"]));
        let result = activate_release(&pool, "beta", &repo2, "master", "integration", LOTE).await;
        assert!(result.is_err());
        assert_eq!(
            integration_column(&pool, "beta").await.as_deref(),
            Some("master")
        );
    }

    #[tokio::test]
    async fn activation_seeds_postgate_state_for_the_new_target() {
        // Master known green: its tip becomes the seeded last_green_sha.
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-p5-seed-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        let master_tip = sha_of(&repo, "master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", &master_tip)
            .await
            .unwrap();

        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        let (target, green): (String, Option<String>) = sqlx::query_as(
            "SELECT target, last_green_sha FROM postgate_state WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .expect("a seeded postgate row");
        assert_eq!(target, "integration");
        assert_eq!(green.as_deref(), Some(master_tip.as_str()));

        // Master with no known green state: the row targets integration and nothing is seeded green,
        // so the first gate measures everything.
        let pool = test_pool().await;
        let (_keep2, repo2) = repo_with_lote("rb-p5-seed2-", false);
        seed_project(&pool, "beta", &repo2).await;
        crate::project::rules::testing::publish_rules(
            "beta",
            "gate_after_land: true\ngate_command: gate\nrelease_branch: master\n",
        );

        activate_release(&pool, "beta", &repo2, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");

        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT target, last_green_sha FROM postgate_state WHERE project_id = 'beta'",
        )
        .fetch_optional(&pool)
        .await
        .expect("read the postgate row");
        if let Some((target, green)) = row {
            assert_eq!(target, "integration");
            assert_eq!(green, None, "an unknown master must not be seeded green");
        }
    }

    #[tokio::test]
    async fn activation_from_the_release_branch_itself_needs_no_other_branch() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-from-master-", true);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");

        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", "master")
            .await
            .expect("the release branch is its own ancestor");

        assert_eq!(outcome, Activation::Activated { rerouted: 0 });
        assert_eq!(sha_of(&repo, "integration"), sha_of(&repo, "master"));
    }

    #[tokio::test]
    async fn a_repeated_activation_writes_nothing() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-again-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");
        activate_release(&pool, "alpha", &repo, "master", "integration", LOTE)
            .await
            .expect("every precondition holds");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integration", "g1")
            .await
            .unwrap();
        // The integration branch has moved on since, as it does with the first land.
        assert!(git_in(&repo, &["checkout", "-q", "integration"]));
        commit_file(&repo, "after.txt");
        assert!(git_in(&repo, &["checkout", "-q", "master"]));

        let outcome = activate_release(&pool, "alpha", &repo, "master", "integration", "master")
            .await
            .expect("an active project is left alone");

        assert_eq!(outcome, Activation::AlreadyActive);
        let green: Option<String> = sqlx::query_scalar(
            "SELECT last_green_sha FROM postgate_state WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .expect("the postgate row");
        assert_eq!(green.as_deref(), Some("g1"));
    }

    #[tokio::test]
    async fn activation_refuses_a_source_branch_that_does_not_exist() {
        let pool = test_pool().await;
        let (_keep, repo) = repo_with_lote("rb-nosource-", false);
        seed_project(&pool, "alpha", &repo).await;
        let _home = publish_release_rules("alpha");

        let err = activate_release(&pool, "alpha", &repo, "master", "integration", "nothere")
            .await
            .unwrap_err();

        assert!(err.contains("source branch `nothere`"), "{err}");
        assert_eq!(
            integration_column(&pool, "alpha").await.as_deref(),
            Some("master")
        );
    }
}
