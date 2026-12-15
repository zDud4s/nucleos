//! Every landing adds exactly one single-parent commit to its target (`landing_message` trailers).
//!
//! The merge is computed as usual in the integration worktree; its tree (with whatever the integration
//! steps committed on top) is then re-committed with the old target as the only parent, before the gate
//! so the measured sha is the published one. The landed branch is never rewritten.

use super::*;

/// Tree branches are `tree/<tree>`, and a leaf's is `tree/<tree>/<leaf>`.
const TREE_BRANCH_PREFIX: &str = "tree/";

pub(super) fn is_leaf_branch(branch: &str) -> bool {
    branch
        .strip_prefix(TREE_BRANCH_PREFIX)
        .is_some_and(|rest| matches!(rest.split_once('/'), Some((tree, leaf)) if !tree.is_empty() && !leaf.is_empty()))
}

/// Whether merging `source` into `target` lands work, so it must become one commit: into the trunk,
/// into the project's integration branch, or a tree leaf into its parent. Merging the trunk or the
/// integration branch INTO another branch is a refresh and stays a merge.
pub(super) fn is_landing(source: &str, target: &str, integration: Option<&str>) -> bool {
    let is_trunk = |branch: &str| matches!(branch, "master" | "main");
    if is_trunk(source) || integration == Some(source) {
        return false;
    }
    is_trunk(target) || integration == Some(target) || child_merge_applies(source, target)
}

/// The target's tip when `source` was already landed there as a squash, which ancestry cannot see and
/// a second merge would answer with an empty commit or a conflict. Anything unanswerable is `None`:
/// the merge then says what is wrong.
pub(super) async fn squash_landed_target(
    project_root: &Path,
    source: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Option<String> {
    let source_ref = format!("refs/heads/{source}");
    let target_ref = format!("refs/heads/{target}");
    landing_of(project_root, &source_ref, &target_ref, deadline)
        .await
        .ok()
        .flatten()?;
    revision(project_root, &target_ref, deadline).await.ok()
}

/// The source tip a just-computed merge brought in: `before` itself on a fast-forward, otherwise the
/// merge commit's second parent. Asked before anything is committed on top of the merge.
pub(super) async fn merged_tip(
    project_root: &Path,
    computed: &Computed,
    before: Option<&str>,
    deadline: std::time::Instant,
) -> Result<String, Outcome> {
    if before == Some(computed.new.as_str()) {
        return Ok(computed.new.clone());
    }
    second_parent(project_root, &computed.new, deadline)
        .await
        .map_err(|reason| Outcome::Failed {
            reason,
            exit_code: None,
            output_tail: String::new(),
        })
}

/// Replaces `computed.new` with one commit of the same tree whose only parent is `computed.old`, and
/// leaves the integration worktree on it. Fails closed: a landing that cannot be squashed is not
/// published.
pub(super) async fn squash_landing(
    project_root: &Path,
    pool: Option<&sqlx::SqlitePool>,
    project_id: &str,
    source: &str,
    tip: &str,
    computed: &mut Computed,
    deadline: std::time::Instant,
) -> Result<(), Outcome> {
    let integration = integration_worktree(project_root);
    let unanswered = |reason: String| Outcome::Failed {
        reason,
        exit_code: None,
        output_tail: String::new(),
    };
    let base = landed_base(&integration, tip, &computed.old, deadline)
        .await
        .map_err(unanswered)?;
    let listed = git(
        &integration,
        &[
            "log",
            "--no-merges",
            "--reverse",
            "--format=%s",
            tip,
            &format!("^{base}"),
            &format!("^{}", computed.old),
            "--",
        ],
        deadline,
    )
    .await?;
    if !listed.succeeded() {
        return Err(failed(
            format!("could not list what {source} is landing"),
            &listed,
        ));
    }
    let work: Vec<String> = listed.stdout.lines().map(str::to_owned).collect();
    let subject = match pool {
        Some(pool) => tree_subject(pool, project_id, source).await,
        None => None,
    };
    let message = landing_message(subject.as_deref().unwrap_or(source), &work, source, tip);

    let tree = format!("{}^{{tree}}", computed.new);
    let made = git(
        &integration,
        &["commit-tree", &tree, "-p", &computed.old, "-m", &message],
        deadline,
    )
    .await?;
    if !made.succeeded() {
        return Err(failed(
            format!("could not make the landing commit of {source}"),
            &made,
        ));
    }
    let sha = made.stdout.trim().to_owned();
    // `--soft`: the tree is the one already checked out, and no hook runs.
    let moved = git(&integration, &["reset", "--soft", &sha], deadline).await?;
    if !moved.succeeded() {
        return Err(failed(
            format!("could not check out the landing commit of {source}"),
            &moved,
        ));
    }
    computed.new = sha;
    Ok(())
}

/// The title of the tree whose feature branch is `branch`: its spec's, else its own, else its
/// purpose. `None` for any other branch, which is then named by itself.
async fn tree_subject(pool: &sqlx::SqlitePool, project_id: &str, branch: &str) -> Option<String> {
    let found: Result<Option<Option<String>>, sqlx::Error> = sqlx::query_scalar(
        "SELECT COALESCE((SELECT s.title FROM specs s WHERE s.tree_id = t.id \
         AND s.project_id = t.project_id LIMIT 1), t.title, t.purpose) \
         FROM tree_jobs t WHERE t.project_id = ? AND t.feature_branch = ? \
         ORDER BY t.rowid DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(branch)
    .fetch_optional(pool)
    .await;
    found
        .ok()
        .flatten()
        .flatten()
        .and_then(|text| text.lines().next().map(|line| line.trim().to_owned()))
        .filter(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit;
    use crate::execution::vcs::{ClaimedRequest, Op, VcsExecutor};

    fn git_text(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit(dir: &Path, file: &str, content: &str, subject: &str) {
        std::fs::write(dir.join(file), content).expect("write");
        git_text(dir, &["add", "-A"]);
        git_text(dir, &["commit", "-m", subject]);
    }

    /// A branch cut from `from`, holding one commit, then back on `master`.
    fn branch(dir: &Path, name: &str, from: &str, file: &str, content: &str, subject: &str) {
        git_text(dir, &["checkout", "-b", name, from]);
        commit(dir, file, content, subject);
        git_text(dir, &["checkout", "master"]);
    }

    const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

    /// `master` holding `shared.txt`, and `feature` cut from it.
    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let (container, repo) = testkit::init_contained_repo("landing-");
        git_text(&repo, &["checkout", "-B", "master"]);
        commit(&repo, "shared.txt", LINES, "base");
        git_text(&repo, &["branch", "feature"]);
        (container, repo)
    }

    fn request(repo: &Path, op: Op, integration: &str) -> ClaimedRequest {
        ClaimedRequest {
            id: 1,
            op,
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: Some(integration.into()),
        }
    }

    async fn run(repo: &Path, op: Op, integration: &str) -> Outcome {
        GitExecutor::default()
            .execute(&request(repo, op, integration))
            .await
    }

    async fn land(repo: &Path, source: &str, target: &str) -> Outcome {
        let op = Op::Merge {
            source: source.into(),
            target: target.into(),
        };
        run(repo, op, target).await
    }

    fn published(outcome: Outcome) -> String {
        match outcome {
            Outcome::Succeeded { sha: Some(sha), .. } => sha,
            other => panic!("expected a published sha, got {other:?}"),
        }
    }

    fn parents(repo: &Path, sha: &str) -> Vec<String> {
        git_text(repo, &["rev-list", "--parents", "-1", sha])
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect()
    }

    fn budget() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(600)
    }

    #[test]
    fn a_refresh_is_not_a_landing() {
        assert!(is_landing("feat/x", "master", None));
        assert!(is_landing("feat/x", "integ", Some("integ")));
        assert!(is_landing("tree/job/leaf", "feat/x", Some("master")));
        assert!(!is_landing("master", "feat/x", Some("master")));
        assert!(!is_landing("integ", "feat/x", Some("integ")));
        assert!(!is_landing("feat/x", "feat/y", None));
        // Only a leaf going into its parent may be merged by fast-forward.
        assert!(child_merge_applies("tree/ticket-1-1/leaf", "fix/ticket-1"));
        assert!(!child_merge_applies("tree/job/leaf", "master"));
        assert!(!child_merge_applies("tree/feat", "master"));
        assert!(!child_merge_applies("tree/job/leaf", "tree/job/other"));
    }

    #[tokio::test]
    async fn a_landing_is_one_single_parent_commit_and_then_reads_as_landed() {
        let (_container, repo) = repo();
        branch(&repo, "feat/x", "master", "a.txt", "a\n", "add a");
        git_text(&repo, &["checkout", "feat/x"]);
        commit(&repo, "b.txt", "b\n", "add b");
        git_text(&repo, &["checkout", "master"]);
        let old = git_text(&repo, &["rev-parse", "master"]);
        let tip = git_text(&repo, &["rev-parse", "feat/x"]);
        assert!(
            !is_landed(&repo, &tip, "master", budget())
                .await
                .expect("answerable")
        );

        let sha = published(land(&repo, "feat/x", "master").await);

        assert_eq!(parents(&repo, &sha), [old]);
        assert_eq!(git_text(&repo, &["rev-parse", "master"]), sha);
        let message = git_text(&repo, &["log", "-1", "--format=%B", &sha]);
        assert!(message.starts_with("feat/x\n"), "{message}");
        assert!(message.contains("- add a\n- add b\n"), "{message}");
        assert!(message.contains("Landed-Branch: feat/x\n"), "{message}");
        assert!(message.contains(&format!("Landed-Tip: {tip}")), "{message}");
        assert!(
            is_landed(&repo, &tip, "master", budget())
                .await
                .expect("answerable")
        );
        let landed = GitExecutor::default()
            .landed_sha(&request(
                &repo,
                Op::Merge {
                    source: "feat/x".into(),
                    target: "master".into(),
                },
                "master",
            ))
            .await;
        assert_eq!(landed.as_deref(), Some(sha.as_str()));
        // Landing it again moves nothing.
        assert_eq!(published(land(&repo, "feat/x", "master").await), sha);
    }

    #[tokio::test]
    async fn a_sibling_merges_the_updated_feature_and_lands_only_its_own_change() {
        let (_container, repo) = repo();
        branch(&repo, "tree/t/a", "feature", "a.txt", "a\n", "work a");
        branch(&repo, "tree/t/b", "feature", "b.txt", "b\n", "work b");
        let first = published(land(&repo, "tree/t/a", "feature").await);
        assert_eq!(parents(&repo, &first).len(), 1);

        git_text(&repo, &["checkout", "tree/t/b"]);
        git_text(&repo, &["merge", "--no-edit", "feature"]);
        git_text(&repo, &["checkout", "master"]);
        let second = published(land(&repo, "tree/t/b", "feature").await);

        assert_eq!(parents(&repo, &second), [first]);
        assert_eq!(
            git_text(
                &repo,
                &["diff", "--name-only", &format!("{second}^"), &second]
            ),
            "b.txt"
        );
        let message = git_text(&repo, &["log", "-1", "--format=%B", &second]);
        assert!(message.contains("- work b"), "{message}");
        assert!(!message.contains("work a"), "{message}");
    }

    /// The merge base of a branch cut from a sibling stays behind the sibling's squash: the same
    /// change merges cleanly, a further edit of the sibling's own lines conflicts.
    #[tokio::test]
    async fn a_branch_cut_from_a_squash_landed_sibling() {
        let (_container, repo) = repo();
        let changed = LINES.replace("two", "TWO");
        branch(
            &repo,
            "tree/t/a",
            "feature",
            "shared.txt",
            &changed,
            "work a",
        );
        branch(&repo, "tree/t/clean", "tree/t/a", "c.txt", "c\n", "work c");
        let again = changed.replace("TWO", "2");
        branch(
            &repo,
            "tree/t/edit",
            "tree/t/a",
            "shared.txt",
            &again,
            "work d",
        );
        published(land(&repo, "tree/t/a", "feature").await);

        let clean = published(land(&repo, "tree/t/clean", "feature").await);
        assert_eq!(
            git_text(
                &repo,
                &["diff", "--name-only", &format!("{clean}^"), &clean]
            ),
            "c.txt"
        );
        let message = git_text(&repo, &["log", "-1", "--format=%B", &clean]);
        assert!(!message.contains("work a"), "{message}");

        let edit = land(&repo, "tree/t/edit", "feature").await;
        assert!(matches!(edit, Outcome::Escalated { .. }), "{edit:?}");
    }

    #[tokio::test]
    async fn a_revert_undoes_a_squash_and_an_old_merge_commit() {
        let (_container, repo) = repo();
        branch(&repo, "feat/x", "master", "a.txt", "a\n", "add a");
        branch(&repo, "feat/old", "master", "o.txt", "o\n", "add o");
        git_text(&repo, &["merge", "--no-ff", "--no-edit", "feat/old"]);
        let merge = git_text(&repo, &["rev-parse", "master"]);
        let squash = published(land(&repo, "feat/x", "master").await);
        for (sha, file) in [(squash, "a.txt"), (merge, "o.txt")] {
            let op = Op::Revert {
                merge_sha: crate::execution::vcs::CommitSha::from(sha.as_str()),
                target: "master".into(),
            };
            let reverted = published(run(&repo, op, "master").await);
            assert_eq!(parents(&repo, &reverted).len(), 1);
            assert!(!repo.join(file).exists(), "{file} should be gone");
        }
    }

    #[tokio::test]
    async fn a_squash_landed_branch_can_be_deleted() {
        let (_container, repo) = repo();
        branch(&repo, "feat/x", "master", "a.txt", "a\n", "add a");
        published(land(&repo, "feat/x", "master").await);
        let op = Op::BranchDelete {
            branch: "feat/x".into(),
        };
        let deleted = run(&repo, op, "master").await;
        assert!(matches!(deleted, Outcome::Succeeded { .. }), "{deleted:?}");
        assert_eq!(git_text(&repo, &["branch", "--list", "feat/x"]), "");
    }
}
