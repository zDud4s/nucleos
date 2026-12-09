//! Recording a leaf's `done` handoff file when its run ended without `node_close`.
//!
//! A leaf is told to write its report at `<state_dir>/nodes/<root>/<node>.md` and then to call
//! `node_close`. A run that wrote the file and exited 0 without the call leaves the branch at work
//! with no report and no live run. The driver calls [`record_done_from_file`] for such a node: a file
//! that parses as a valid `done` report is recorded through `close::close_node`, the same path
//! `node_close` takes (so the same validation), and the gate starts. Anything else is `Ok(false)`
//! and the caller falls through to the rescue and the owner decision. A `split` file (status
//! `done`) goes the same path: the close path records it for a held top node.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::close::close_node;
use super::report::parse_report;
use crate::state::AppState;
use crate::work_nodes::{self, NodeLimits};

/// The state directory of the node's project, when the machine and the project name one.
fn state_dir_of(state: &AppState, project_id: Option<&str>) -> Option<PathBuf> {
    crate::project::state::dir(state.machine_config_root.as_deref()?, project_id?)
}

/// [`record_done_from_file`] with the state directory the daemon would use for the node.
pub(super) async fn record_done_for_node(state: &AppState, node_id: &str) -> Result<bool, String> {
    let node = work_nodes::get(&state.pool, node_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(state_dir) = state_dir_of(state, node.project_id.as_deref()) else {
        return Ok(false);
    };
    record_done_from_file(&state.pool, &state_dir, node_id).await
}

/// Records the node's handoff file as its report when the file is a valid `done` report written
/// during the node's latest launch. `Ok(true)` when it was recorded; `Ok(false)` when there is
/// nothing to record (open node with a run, file missing, stale, not `done`, or refused by the
/// close path's validation, which is logged).
pub(super) async fn record_done_from_file(
    pool: &SqlitePool,
    state_dir: &Path,
    node_id: &str,
) -> Result<bool, String> {
    let node = work_nodes::get(pool, node_id)
        .await
        .map_err(|e| e.to_string())?;
    if node.closed_at.is_some() || node.run_id.is_none() {
        return Ok(false);
    }
    let file = state_dir
        .join("nodes")
        .join(&node.root_id)
        .join(format!("{}.md", node.id));
    let Ok(text) = tokio::fs::read_to_string(&file).await else {
        return Ok(false);
    };
    let parsed = parse_report(&text);
    // A `split` file is the report of a top node that handed its work to children (ticket #787):
    // the close path records it for a held top node, with or without a child (tickets #786, #777).
    if parsed.status != "done" || !matches!(parsed.outcome.as_str(), "done" | "split") {
        return Ok(false);
    }
    if written_before_latest_launch(pool, node_id, &file).await? {
        return Ok(false);
    }
    match close_node(
        pool,
        state_dir,
        node_id,
        &NodeLimits::default(),
        &text,
        None,
        None,
    )
    .await
    {
        Ok(_) => Ok(true),
        Err(error) => {
            tracing::warn!(node = node_id, %error, "the node's handoff file was not accepted as its report");
            Ok(false)
        }
    }
}

/// A file older than the node's latest launch belongs to an earlier run (an owner's answer asked for
/// more work), so it is not this run's report. An unreadable stamp is not evidence of staleness.
async fn written_before_latest_launch(
    pool: &SqlitePool,
    node_id: &str,
    file: &Path,
) -> Result<bool, String> {
    let launched: Option<String> =
        sqlx::query_scalar("SELECT MAX(created_at) FROM tree_launches WHERE node_id = ?")
            .bind(node_id)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(launched) = launched.and_then(|s| DateTime::parse_from_rfc3339(&s).ok()) else {
        return Ok(false);
    };
    let Ok(modified) = std::fs::metadata(file).and_then(|m| m.modified()) else {
        return Ok(false);
    };
    let modified: DateTime<Utc> = SystemTime::into(modified);
    Ok(modified < launched.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::report::OUTCOME_STATUS;
    use crate::tree_job::store::{self, TreeJob};
    use crate::work_nodes::{Node, OpenArgs};

    const JOB: &str = "job-1";
    const STAMP: &str = "2026-11-26T10:00:00+00:00";

    struct Fixture {
        pool: SqlitePool,
        dir: tempfile::TempDir,
        leaf: Node,
    }

    async fn open(pool: &SqlitePool, parent: Option<&str>, kind: &str) -> Node {
        let args = OpenArgs {
            parent_id: parent.map(str::to_owned),
            kind: kind.into(),
            title: kind.into(),
            goal: "goal".into(),
            ..OpenArgs::default()
        };
        let opened = work_nodes::open(pool, None, &NodeLimits::default(), &args)
            .await
            .unwrap();
        work_nodes::get(pool, &opened.id).await.unwrap()
    }

    /// A job whose branch `b` is `building` on the leaf, which has run 7.
    async fn fixture() -> Fixture {
        let pool = crate::testdb::fresh_pool().await;
        let root = open(&pool, None, "root").await;
        let leaf = open(&pool, Some(&root.id), "leaf").await;
        let mut manifest = Manifest::new(JOB, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        let mut branch = Branch::new("b", &[], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(leaf.id.clone());
        manifest.branches.insert("b".to_owned(), branch);
        store::save(
            &pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: root.id.clone(),
                project_id: None,
                feature_branch: Some("feat/tree".to_owned()),
                goal: "Ship it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: STAMP.to_owned(),
                updated_at: STAMP.to_owned(),
            },
        )
        .await
        .unwrap();
        for id in [&root.id, &leaf.id] {
            sqlx::query("UPDATE work_nodes SET tree_job_id = ? WHERE id = ?")
                .bind(JOB)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE work_nodes SET run_id = '7' WHERE id = ?")
            .bind(&leaf.id)
            .execute(&pool)
            .await
            .unwrap();
        let leaf = work_nodes::get(&pool, &leaf.id).await.unwrap();
        Fixture {
            pool,
            dir: tempfile::tempdir().unwrap(),
            leaf,
        }
    }

    impl Fixture {
        fn write(&self, text: &str) {
            let dir = self.dir.path().join("nodes").join(&self.leaf.root_id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{}.md", self.leaf.id)), text).unwrap();
        }

        async fn recorded(&self) -> Vec<(String, String)> {
            sqlx::query_as(
                "SELECT key, result FROM tree_transitions \
                 WHERE node_id = ? AND transition = 'report'",
            )
            .bind(&self.leaf.id)
            .fetch_all(&self.pool)
            .await
            .unwrap()
        }

        async fn go(&self) -> bool {
            record_done_from_file(&self.pool, self.dir.path(), &self.leaf.id)
                .await
                .unwrap()
        }
    }

    fn report(node: &Node, outcome: &str) -> String {
        let status = OUTCOME_STATUS
            .iter()
            .find(|(name, _)| *name == outcome)
            .map_or("done", |&(_, status)| status);
        let reason = if matches!(outcome, "blocked" | "failed") {
            "Stuck."
        } else {
            "none"
        };
        format!(
            "# Node Handoff\n\nNode ID: {}\nRoot ID: {}\nStatus: {status}\nRole: leaf\n\
             Outcome: {outcome}\nContract used: none\n\n## Summary\nDid it.\n\n\
             ## What was done\n- did it\n\n## Decisions\nnone\n\n## Files touched\n- a.rs\n\n\
             ## Commands for the root\nnone\n\n## Open items / next step\nnone\n\n\
             ## Blocked reason\n{reason}\n",
            node.id, node.root_id
        )
    }

    #[tokio::test]
    async fn a_valid_done_file_is_recorded_under_the_run_and_the_node_stays_open() {
        let f = fixture().await;
        f.write(&report(&f.leaf, "done"));
        assert!(f.go().await);
        assert_eq!(f.recorded().await, [("7".to_owned(), "done".to_owned())]);
        let row = work_nodes::get(&f.pool, &f.leaf.id).await.unwrap();
        assert_eq!(row.closed_at, None);
        assert!(row.handoff_path.is_some());
    }

    #[tokio::test]
    async fn recording_twice_keeps_the_first_report() {
        let f = fixture().await;
        f.write(&report(&f.leaf, "done"));
        assert!(f.go().await);
        assert!(f.go().await);
        assert_eq!(f.recorded().await.len(), 1);
    }

    #[tokio::test]
    async fn a_missing_file_records_nothing() {
        let f = fixture().await;
        assert!(!f.go().await);
        assert!(f.recorded().await.is_empty());
    }

    #[tokio::test]
    async fn a_file_that_is_not_done_is_left_to_the_rescue() {
        let f = fixture().await;
        for outcome in ["blocked", "failed"] {
            f.write(&report(&f.leaf, outcome));
            assert!(!f.go().await, "{outcome}");
        }
        assert!(f.recorded().await.is_empty());
    }

    /// An orchestrator's `split` report, as a top node that handed its work to children writes it.
    fn split_report(node: &Node) -> String {
        report(node, "split")
            .replace("Role: leaf", "Role: orchestrator")
            .replace("## Files touched\n- a.rs", "## Files touched\nnone")
    }

    /// Ticket #787: a top node's `split` file is recorded, so the driver sees a report and does
    /// not rescue the node.
    #[tokio::test]
    async fn a_split_file_of_a_top_node_with_a_child_is_recorded() {
        let f = fixture().await;
        let mut job = store::load(&f.pool, JOB).await.unwrap().unwrap();
        let mut kid = Branch::new("b-x", &[], "core", None);
        kid.state = "queued".to_owned();
        kid.parent = Some("b".to_owned());
        job.manifest.branches.insert("b-x".to_owned(), kid);
        store::update(&f.pool, &job).await.unwrap();
        f.write(&split_report(&f.leaf));

        assert!(f.go().await);
        assert_eq!(f.recorded().await, [("7".to_owned(), "done".to_owned())]);
        let row = work_nodes::get(&f.pool, &f.leaf.id).await.unwrap();
        assert_eq!(row.closed_at, None);
    }

    /// Tickets #786, #777: the close path records a held top node's split with no child too (the
    /// child may not exist yet), so the file is recorded the same way.
    #[tokio::test]
    async fn a_split_file_of_a_top_node_with_no_child_is_recorded() {
        let f = fixture().await;
        f.write(&split_report(&f.leaf));

        assert!(f.go().await);
        assert_eq!(f.recorded().await, [("7".to_owned(), "done".to_owned())]);
        let row = work_nodes::get(&f.pool, &f.leaf.id).await.unwrap();
        assert_eq!(row.closed_at, None);
    }

    #[tokio::test]
    async fn a_file_that_does_not_parse_or_belongs_to_another_node_records_nothing() {
        let f = fixture().await;
        f.write("I finished, everything works.");
        assert!(!f.go().await);
        f.write(&report(&f.leaf, "done").replace(&f.leaf.id, "someone-else"));
        assert!(!f.go().await);
        assert!(f.recorded().await.is_empty());
    }

    #[tokio::test]
    async fn a_file_older_than_the_latest_launch_is_not_this_runs_report() {
        let f = fixture().await;
        f.write(&report(&f.leaf, "done"));
        sqlx::query(
            "INSERT INTO tree_launches (node_id, key, prompt, project_id, cwd, mode, created_at) \
             VALUES (?, 'decision-1', 'p', NULL, NULL, 'work', '2999-01-01T00:00:00+00:00')",
        )
        .bind(&f.leaf.id)
        .execute(&f.pool)
        .await
        .unwrap();
        assert!(!f.go().await);
        assert!(f.recorded().await.is_empty());
    }

    #[tokio::test]
    async fn a_node_with_no_run_or_already_closed_records_nothing() {
        let f = fixture().await;
        f.write(&report(&f.leaf, "done"));
        sqlx::query("UPDATE work_nodes SET run_id = NULL WHERE id = ?")
            .bind(&f.leaf.id)
            .execute(&f.pool)
            .await
            .unwrap();
        assert!(!f.go().await);
    }
}
