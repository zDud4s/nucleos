//! Before a branch's gate starts: a branch that adds `core/migrations/NNNN_x.sql` when the integration
//! branch already has a different `NNNN_*.sql` can only fail (`migration_numbers`, then every DB test
//! on a duplicate `_sqlx_migrations.version`), and the full test run would hold a broker slot for
//! hours. The collision is answered as a red gate instead, so the branch's fix run renames the file.
//! Fail-open: any git or database error lets the gate start as before.

use std::path::Path;
use std::time::Instant;

use crate::execution::git_exec::{self, OPERATION_TIMEOUT};
use crate::task_claims::detect::colliding_numbers;

const MIGRATIONS_DIR: &str = "core/migrations";

/// Appended to every message that names `scripts/new-migration.py`, which an unattended run may not run.
pub(super) const UNATTENDED_FALLBACK: &str = "An unattended run is refused that script: there, create core/migrations/<id>_<name>.sql \
    with the Write tool, where <id> is the output of `date -u +%Y%m%d%H%M%S` (never guessed, \
    hand-typed or max+1) that no existing migration uses, and <name> is snake_case.";

/// The fix message for the first collision between the migrations `target` has and the ones the
/// branch has, or `None` when no number is shared by two different files. Only file names are
/// compared, so a 14-digit timestamp id never collides with a 4-digit one.
pub(super) fn collision_message(
    target: &str,
    target_files: &[String],
    branch_files: &[String],
) -> Option<String> {
    let first = colliding_numbers(target_files, branch_files)
        .into_iter()
        .next()?;
    Some(format!(
        "{MIGRATIONS_DIR}/{} uses version {}, which {target} already has as {MIGRATIONS_DIR}/{}. \
         Rename it with a fresh id: python scripts/new-migration.py <name> (move the SQL into the \
         new file and delete the old one), commit, and end. {UNATTENDED_FALLBACK}",
        first.branch_file, first.number, first.target_file
    ))
}

/// The message to answer instead of gating `worktree`'s HEAD against `target`, or `None` when there
/// is no collision or git cannot list either side.
pub(super) async fn refusal_against(worktree: &Path, target: &str) -> Option<String> {
    // The name reaches git's argv: never let it read as an option.
    if target.starts_with('-') {
        return None;
    }
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let theirs = git_exec::list_dir_names(worktree, target, MIGRATIONS_DIR, deadline)
        .await
        .ok()?;
    let ours = git_exec::list_dir_names(worktree, "HEAD", MIGRATIONS_DIR, deadline)
        .await
        .ok()?;
    collision_message(target, &theirs, &ours)
}

/// [`refusal_against`] the project's integration branch; `None` when the job, its project or the
/// branch cannot be read.
pub(super) async fn refusal(
    pool: &sqlx::SqlitePool,
    job_id: &str,
    worktree: &str,
) -> Option<String> {
    let job = super::store::load(pool, job_id).await.ok()??;
    let project = job.project_id.as_deref()?;
    let root = job.manifest.project_root.clone();
    let target = crate::execution::land::integration_branch(
        pool,
        project,
        Path::new(&root),
        Instant::now() + OPERATION_TIMEOUT,
    )
    .await
    .ok()?;
    refusal_against(Path::new(worktree), target.as_str()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_shared_number_with_another_name_skips_the_gate_with_the_rename_message() {
        let message = collision_message(
            "master",
            &names(&["0427_a.sql", "0428_capacity_estimates.sql"]),
            &names(&["0427_a.sql", "0428_answer_check.sql"]),
        )
        .expect("a collision");
        assert!(
            message.contains("core/migrations/0428_answer_check.sql uses version 0428"),
            "{message}"
        );
        assert!(
            message.contains("master already has as core/migrations/0428_capacity_estimates.sql"),
            "{message}"
        );
        assert!(
            message.contains("python scripts/new-migration.py"),
            "{message}"
        );
        assert!(message.contains("date -u +%Y%m%d%H%M%S"), "{message}");
    }

    #[test]
    fn no_shared_number_lets_the_gate_run() {
        assert_eq!(
            collision_message(
                "master",
                &names(&["0427_a.sql", "0428_b.sql"]),
                &names(&["0427_a.sql", "0428_b.sql", "0429_c.sql"]),
            ),
            None
        );
    }

    #[test]
    fn a_timestamp_id_does_not_collide_with_a_four_digit_one() {
        assert_eq!(
            collision_message(
                "master",
                &names(&["0428_b.sql"]),
                &names(&["20261221103000_x.sql"]),
            ),
            None
        );
        assert_eq!(
            collision_message(
                "master",
                &names(&["20261221103000_x.sql"]),
                &names(&["20261221103000_x.sql", "0428_b.sql"]),
            ),
            None
        );
    }

    #[test]
    fn the_same_timestamp_id_under_another_name_collides() {
        let message = collision_message(
            "master",
            &names(&["20261221103000_x.sql"]),
            &names(&["20261221103000_y.sql"]),
        )
        .expect("one timestamp version used by two files is a collision");
        assert!(message.contains("20261221103000_y.sql"), "{message}");
    }

    fn git(repo: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn add_migration(repo: &Path, name: &str) {
        let dir = repo.join(MIGRATIONS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), "-- sql\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-m", name]);
    }

    #[tokio::test]
    async fn the_listing_finds_a_collision_on_the_checked_out_head_and_fails_open_on_git_errors() {
        let container = space_free_tempdir("migration-precheck-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        git(&repo, &["branch", "-M", "master"]);
        add_migration(&repo, "0275_base.sql");
        git(&repo, &["checkout", "-b", "feat/a"]);
        add_migration(&repo, "0276_branch.sql");
        git(&repo, &["checkout", "master"]);
        add_migration(&repo, "0276_target.sql");
        // The worktree stands on the branch: its HEAD is the branch's tip.
        git(&repo, &["checkout", "feat/a"]);
        let message = refusal_against(&repo, "master").await.expect("collision");
        assert!(message.contains("0276_branch.sql"), "{message}");
        assert!(message.contains("0276_target.sql"), "{message}");
        // A target git cannot read lets the gate start.
        assert_eq!(refusal_against(&repo, "gone").await, None);
        assert_eq!(refusal_against(&repo, "-x").await, None);
    }
}
