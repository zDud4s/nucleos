//! A node run that died at spawn on a permanent error (`retry::is_permanent_spawn_error`).
//!
//! Such a run ends `failed` with no output and the error only in `runs.stderr`, and every new start
//! hits the same error. So `wrap` records it as a watchdog failure (which parks the branch, asks on
//! the root) instead of relaunching, and the driver gives it no rescue run but asks the owner.

use sqlx::SqlitePool;

use crate::state::AppState;

/// `rescue::attempt`, except that a permanent spawn death gets no run: `Ok(false)`, as when the
/// rescue is already spent.
pub(super) async fn rescue(
    state: &AppState,
    node_id: &str,
    dead_run: &str,
    suffix: &str,
) -> Result<bool, String> {
    if permanent_error(&state.pool, dead_run).await?.is_some() {
        return Ok(false);
    }
    super::rescue::attempt(state, node_id, dead_run, suffix).await
}

/// The error of `run_id` when that run failed with no output on a permanent spawn error.
pub(super) async fn permanent_error(
    pool: &SqlitePool,
    run_id: &str,
) -> Result<Option<String>, String> {
    let Ok(number) = run_id.parse::<i64>() else {
        return Ok(None);
    };
    let Some((status, output)) = crate::execution::runs::run_output::get_with_status(pool, number)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if status != "failed" || !output.stdout.as_deref().unwrap_or("").is_empty() {
        return Ok(None);
    }
    Ok(output
        .stderr
        .filter(|error| super::retry::is_permanent_spawn_error(error)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::state::AppState;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::open::{self, StoredLaunch};
    use crate::tree_job::store::{self, TreeJob};
    use crate::tree_job::{driver, wrap};

    const JOB: &str = "spawn-job";
    const NODE: &str = "spawn-node";
    const CREATED: &str = "2026-12-10T00:00:00+00:00";
    const DEAD_RUN: i64 = 61;
    const TOO_LONG: &str = "failed to spawn: The filename or extension is too long. (os error 206)";

    /// A building branch topped by `NODE`, whose run `DEAD_RUN` failed with no output and `stderr`.
    async fn dead_top_node(stderr: &str) -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;

        let mut manifest = Manifest::new(JOB, "feat/spawn", "Start the run", "C:/nowhere", &[]);
        manifest.state = "open".to_owned();
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            &state.pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: "spawn-root".to_owned(),
                project_id: None,
                feature_branch: Some("feat/spawn".to_owned()),
                goal: "Start the run".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: CREATED.to_owned(),
                updated_at: CREATED.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, 'spawn-root', 0, 'orchestrator', 'title', 'goal', 'running', ?, ?, ?, ?)",
        )
        .bind(NODE)
        .bind(DEAD_RUN.to_string())
        .bind(JOB)
        .bind(CREATED)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, stderr, created_at) \
             VALUES (?, 'original prompt', 'failed', ?, ?)",
        )
        .bind(DEAD_RUN)
        .bind(stderr)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();
        open::save_launch(
            &state.pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: "initial".to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        state
    }

    async fn launches(state: &AppState, prefix: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions \
             WHERE node_id = ? AND transition = 'launch' AND key LIKE ?",
        )
        .bind(NODE)
        .bind(format!("{prefix}%"))
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    async fn branch_state(state: &AppState) -> String {
        let job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.manifest.branches["branch"].state.clone()
    }

    async fn decisions(state: &AppState) -> Vec<(String, String)> {
        sqlx::query_as("SELECT id, question FROM decisions WHERE node_id = ?")
            .bind(NODE)
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_permanent_spawn_death_parks_the_branch_once_and_an_answer_starts_it_again() {
        let state = dead_top_node(TOO_LONG).await;

        wrap::tick(&state).await;
        assert_eq!(branch_state(&state).await, "parked");
        wrap::tick(&state).await;

        assert_eq!(branch_state(&state).await, "parked");
        assert_eq!(launches(&state, "").await, 0);
        let asked = decisions(&state).await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].1.contains("os error 206"), "{asked:?}");

        let answered = open::answer_and_relaunch(&state, &asked[0].0, "fixed it", "shell")
            .await
            .unwrap();
        assert!(answered.relaunched.is_some(), "{answered:?}");
        assert_eq!(branch_state(&state).await, "building");
        wrap::tick(&state).await;
        assert_eq!(launches(&state, "").await, 1);
        assert_eq!(decisions(&state).await.len(), 1);
    }

    #[tokio::test]
    async fn an_ordinary_death_with_no_output_is_still_relaunched_as_died() {
        let state = dead_top_node("the process exited with code 1").await;

        wrap::tick(&state).await;

        assert_eq!(launches(&state, "died-").await, 1);
        assert_eq!(branch_state(&state).await, "building");
    }

    #[tokio::test]
    async fn the_driver_gives_a_permanent_spawn_death_no_rescue_run_and_asks_the_owner() {
        let state = dead_top_node(TOO_LONG).await;

        driver::advance_job(&state, JOB).await;

        assert_eq!(launches(&state, "").await, 0);
        assert_eq!(branch_state(&state).await, "parked");
        let asked = decisions(&state).await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].1.contains("os error 206"), "{asked:?}");
    }
}
