//! The land rule: a gate red only on what the integration branch already has does not hold a merge
//! into it, and records nothing green.

use super::*;

/// What libtest prints for `ids` failing, then `extra`.
fn reds(ids: &[&str], extra: &str) -> String {
    let lines: String = ids
        .iter()
        .map(|id| format!("test {id} ... FAILED\\n"))
        .collect();
    format!(
        "printf 'running {n} tests\\n{lines}\\ntest result: FAILED. 0 passed; {n} failed; 0 ignored\\n{extra}'",
        n = ids.len()
    )
}

/// Commits on `master` a map whose one group is red everywhere: `at_base` without the branch's
/// `feature.txt`, `merged` with it. Its `select` is what lets the proof run one id at the base: a
/// group without one is never measured there, so none of its reds is ever proven.
fn commit_red_map(repo: &Path, at_base: &str, merged: &str) {
    let script = format!("if [ -f feature.txt ]; then {merged}; else {at_base}; fi; exit 1");
    let command = format!("|-\n        sh -c \"{script}\"");
    std::fs::write(
        repo.join(crate::tests_map::MAP_FILE),
        format!(
            "version: 1\ntests:\n  no_test: [seed.txt, probe.txt]\n  groups:\n    feature:\n      \
             paths: [feature.txt]\n      check: {command}\n      command: {command}\n      \
             select: {command} {{filter}}\n      \
             filters:\n        - {{paths: [feature.txt], expr: 'test(feature)'}}\n"
        ),
    )
    .expect("write the map");
    assert!(git_ok(repo, &[OsStr::new("add"), OsStr::new("-A")]));
    assert!(git_ok(
        repo,
        &[
            OsStr::new("commit"),
            OsStr::new("-m"),
            OsStr::new("add the map")
        ]
    ));
}

struct Landed {
    outcome: Outcome,
    moved: bool,
    proven: bool,
    pool: sqlx::SqlitePool,
}

/// Lands `feat/x` into `master`, the integration branch, with `release` as the release branch.
async fn land_red(at_base: &str, merged: &str, release: &str) -> Landed {
    let _lock = crate::execution::worktree::test_env_lock();
    let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-land-rule-");
    let roots = space_free_tempdir("nucleos-gitexec-wt-");
    let _env = WorktreeRootEnv::set(roots.path());
    commit_red_map(&repo, at_base, merged);
    write_autopilot_rules(&format!(
        "{BOTH_SWITCHES}gate_command: {GREEN_GATE}\nrelease_branch: {release}\n"
    ));
    let pool = crate::testdb::fresh_pool().await;
    roster(&pool, &repo).await;
    let executor = verify_executor(&pool, container.path());
    let before = sha_of(&repo, "master");

    let outcome = land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

    let ticket: i64 = sqlx::query_scalar("SELECT id FROM verify_requests WHERE caller = 'merge:7'")
        .fetch_one(&pool)
        .await
        .expect("the merge was gated by scope");
    let proven = crate::verify::merge_base_proof::all_red_proven_inherited(&pool, ticket)
        .await
        .expect("read the proof");
    Landed {
        outcome,
        moved: sha_of(&repo, "master") != before,
        proven,
        pool,
    }
}

/// Lands on the integration branch, and the landed sha is neither covered nor promotable.
#[tokio::test]
async fn only_inherited_reds_land_and_are_not_recorded_green() {
    let red = reds(&["other::boom"], "");

    let landed = land_red(&red, &red, "release").await;

    assert!(
        matches!(landed.outcome, Outcome::Succeeded { .. }),
        "{:?}",
        landed.outcome
    );
    assert!(landed.moved && landed.proven);
    // `enqueue_promotion_if_due` queues only this state's `promotable_green`: there is none.
    assert!(
        crate::verify::postgate::load(&landed.pool, "alpha")
            .await
            .unwrap()
            .is_none(),
        "an inherited-red sha was recorded"
    );
}

#[tokio::test]
async fn one_red_of_its_own_holds_the_merge() {
    let landed = land_red(
        &reds(&["other::boom"], ""),
        &reds(&["other::boom", "other::own"], ""),
        "release",
    )
    .await;

    assert!(
        matches!(landed.outcome, Outcome::Failed { .. }),
        "{:?}",
        landed.outcome
    );
    assert!(!landed.moved && !landed.proven);
}

#[tokio::test]
async fn a_red_naming_a_file_the_merge_changes_is_never_excused() {
    let red = reds(&["other::boom"], "panicked at ./feature.txt:1:1\\n");

    let landed = land_red(&red, &red, "release").await;

    assert!(
        matches!(landed.outcome, Outcome::Failed { .. }),
        "{:?}",
        landed.outcome
    );
    assert!(!landed.moved && !landed.proven);
}

#[tokio::test]
async fn the_release_branch_takes_no_inherited_red() {
    let red = reds(&["other::boom"], "");

    let landed = land_red(&red, &red, "master").await;

    assert!(
        matches!(landed.outcome, Outcome::Failed { .. }),
        "{:?}",
        landed.outcome
    );
    assert!(!landed.moved);
}
