//! When a tree ended and how long it waited for a lane: `ended_at` in `manifest.extra`, and the
//! four fields a tree's responses expose beside `created_at`.

use serde::Serialize;
use serde_json::Value;

use super::model::{JOB_TERMINAL_STATE, Manifest};
use super::store::TreeJob;

/// The `manifest.extra` key holding the time the tree first became terminal.
const ENDED_AT: &str = "ended_at";

/// Under these names in a tree's responses; each is null when nothing recorded it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TreeMetrics {
    /// Null while the tree is live.
    pub ended_at: Value,
    pub lane_count_used: Value,
    pub lane_count_broker: Value,
    pub lane_wait_s: Value,
}

impl TreeMetrics {
    /// From a tree's `state` and its manifest as JSON, where `extra` is flattened into the top level.
    pub fn of(state: &str, manifest: &Value) -> Self {
        let field = |key: &str| manifest.get(key).cloned().unwrap_or(Value::Null);
        TreeMetrics {
            ended_at: if state == JOB_TERMINAL_STATE {
                field(ENDED_AT)
            } else {
                Value::Null
            },
            lane_count_used: field("lane_count_used"),
            lane_count_broker: field("lane_count_broker"),
            lane_wait_s: field("lane_wait_s"),
        }
    }
}

/// Puts the [`TreeMetrics`] beside `created_at` in a tree's status, which carries `state` and
/// `manifest`.
pub(super) fn add_to(status: &mut Value) {
    let metrics = TreeMetrics::of(
        status["state"].as_str().unwrap_or_default(),
        &status["manifest"],
    );
    if let (Some(status), Ok(Value::Object(fields))) =
        (status.as_object_mut(), serde_json::to_value(metrics))
    {
        status.extend(fields);
    }
}

/// Records `at` as the end of the tree, unless an earlier end is already recorded.
pub(super) fn stamp(manifest: &mut Manifest, at: &str) {
    manifest
        .extra
        .entry(ENDED_AT.to_owned())
        .or_insert_with(|| Value::String(at.to_owned()));
}

/// The manifest `store::update` has to write instead of `job.manifest`, when that one lacks the end
/// time: the one `before` already holds (a caller's copy may predate it), or `job.updated_at` when
/// this write is what finishes the tree. A tree that finished unstamped stays unstamped.
pub(super) fn stamped(before: &TreeJob, job: &TreeJob) -> Option<Manifest> {
    if job.manifest.extra.contains_key(ENDED_AT) {
        return None;
    }
    let at = match before.manifest.extra.get(ENDED_AT) {
        Some(at) => at.as_str()?,
        None if job.state == JOB_TERMINAL_STATE && before.state != JOB_TERMINAL_STATE => {
            &job.updated_at
        }
        None => return None,
    };
    let mut manifest = job.manifest.clone();
    stamp(&mut manifest, at);
    Some(manifest)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::SqlitePool;

    use super::*;
    use crate::tree_job::store::{load, save, update};

    const FIRST: &str = "2026-12-20T10:00:00+00:00";
    const LATER: &str = "2026-12-21T10:00:00+00:00";

    async fn live(pool: &SqlitePool) -> TreeJob {
        let job = TreeJob {
            id: "job-1".to_owned(),
            root_node_id: "job-1-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/x".to_owned()),
            goal: "goal".to_owned(),
            state: "running".to_owned(),
            manifest: Manifest::new("job-1", "feat/x", "goal", "job-1-root", &[]),
            contract: None,
            created_at: "2026-12-19T10:00:00+00:00".to_owned(),
            updated_at: "2026-12-19T10:00:00+00:00".to_owned(),
        };
        save(pool, &job).await.unwrap();
        job
    }

    async fn metrics(pool: &SqlitePool) -> TreeMetrics {
        let job = load(pool, "job-1").await.unwrap().unwrap();
        TreeMetrics::of(&job.state, &serde_json::to_value(&job.manifest).unwrap())
    }

    #[tokio::test]
    async fn a_live_tree_has_no_end_and_no_lane_numbers() {
        let pool = crate::testdb::fresh_pool().await;
        let job = live(&pool).await;
        update(&pool, &job).await.unwrap();

        assert_eq!(
            serde_json::to_value(metrics(&pool).await).unwrap(),
            json!({
                "ended_at": null,
                "lane_count_used": null,
                "lane_count_broker": null,
                "lane_wait_s": null,
            })
        );
    }

    #[tokio::test]
    async fn the_first_end_survives_later_writes_of_a_stale_copy() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = live(&pool).await;
        job.state = JOB_TERMINAL_STATE.to_owned();
        job.updated_at = FIRST.to_owned();
        update(&pool, &job).await.unwrap();
        assert_eq!(metrics(&pool).await.ended_at, json!(FIRST));

        job.updated_at = LATER.to_owned();
        update(&pool, &job).await.unwrap();

        assert_eq!(metrics(&pool).await.ended_at, json!(FIRST));
    }

    #[tokio::test]
    async fn a_tree_already_finished_without_an_end_is_not_given_one() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = live(&pool).await;
        sqlx::query("UPDATE tree_jobs SET state = ? WHERE id = 'job-1'")
            .bind(JOB_TERMINAL_STATE)
            .execute(&pool)
            .await
            .unwrap();
        job.state = JOB_TERMINAL_STATE.to_owned();
        job.updated_at = LATER.to_owned();
        update(&pool, &job).await.unwrap();

        assert_eq!(metrics(&pool).await.ended_at, Value::Null);
    }

    #[test]
    fn a_status_gains_the_four_fields_beside_created_at() {
        let mut status = json!({
            "state": JOB_TERMINAL_STATE,
            "created_at": FIRST,
            "manifest": { "ended_at": LATER, "lane_count_used": 3 },
        });

        add_to(&mut status);

        assert_eq!(status["created_at"], json!(FIRST));
        assert_eq!(status["ended_at"], json!(LATER));
        assert_eq!(status["lane_count_used"], json!(3));
        for absent in ["lane_count_broker", "lane_wait_s"] {
            assert_eq!(status.get(absent), Some(&Value::Null), "{absent}");
        }
    }

    #[test]
    fn lane_numbers_are_read_from_the_manifest_under_the_same_names() {
        let manifest = json!({
            "lane_count_used": 2,
            "lane_count_broker": null,
            "lane_wait_s": 41,
            "ended_at": FIRST,
        });

        let metrics = TreeMetrics::of("running", &manifest);

        assert_eq!(metrics.ended_at, Value::Null);
        assert_eq!(metrics.lane_count_used, json!(2));
        assert_eq!(metrics.lane_count_broker, Value::Null);
        assert_eq!(metrics.lane_wait_s, json!(41));
    }
}
