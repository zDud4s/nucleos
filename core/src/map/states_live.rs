//! The live layer of the state machines (diagramas vivos §2 D6): per entity, how many instances sit
//! in each state, which transitions happened in the last N hours (they thicken the edges), which
//! states the log has never seen, and the path one instance walked. All of it is read from
//! `state_transitions`; the skeleton (states and edges) stays the extractor's (`map/states.rs`).

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::SqlitePool;

/// Window of the edge weights when the caller names none.
pub const DEFAULT_HOURS: i64 = 24;
/// Longest window a caller may ask for (30 days).
pub const MAX_HOURS: i64 = 24 * 30;
/// Instances listed per entity; the counts still count all of them.
pub const MAX_INSTANCES: i64 = 200;
/// Steps returned for one instance's path (the newest ones).
pub const MAX_STEPS: i64 = 500;

/// Every entity the diagram draws: the `entity_kind` the log uses, and the tables of the extractor
/// that name its machine. An entity nobody records yet still gets an answer (all states "never
/// observed"), so a missing recorder shows up on the diagram instead of hiding.
pub const ENTITIES: &[(&str, &[&str])] = &[
    ("run", &["runs"]),
    ("job_item", &["job_nodes", "job_items"]),
    ("tree_branch", &["tree_jobs", "tree_branches", "branches"]),
    ("vcs_request", &["vcs_requests"]),
    ("verify_run", &["verify_runs", "verify_units"]),
    ("task_claim", &["task_claims"]),
    ("spec", &["specs"]),
    ("proposal", &["proposals"]),
    // Not `PostgateState`: that enum spells its states unlike the log, so its live layer would read
    // as never observed.
    ("postgate", &["postgate_state"]),
    ("chat_ask", &["chat_asks"]),
];

/// What the skeleton of `kind` draws: its states, and its moves where they are declared
/// (`transition::skeleton::SKELETONS`). A `status` table declares states only; its moves are the
/// extractor's.
fn skeleton_of(kind: &str, tables: &[String]) -> (Vec<String>, Vec<Move>) {
    use crate::transition::skeleton::{KNOWN_STATES, SKELETONS};
    let owned = |states: &[&str]| states.iter().map(|s| (*s).to_string()).collect();
    if let Some(skeleton) = SKELETONS.iter().find(|s| s.entity == kind) {
        let moves = skeleton
            .transitions
            .iter()
            .map(|(from, to)| Move {
                from: (*from).to_string(),
                to: (*to).to_string(),
            })
            .collect();
        return (owned(skeleton.states), moves);
    }
    let states = KNOWN_STATES
        .iter()
        .copied()
        .chain(crate::map::states::KNOWN_STATES)
        .find(|(table, _)| tables.iter().any(|t| t == table))
        .map_or_else(Vec::new, |(_, states)| owned(states));
    (states, Vec::new())
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Live {
    pub hours: i64,
    pub seq: i64,
    pub entities: Vec<Entity>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Entity {
    pub kind: String,
    pub tables: Vec<String>,
    /// Every state the log has ever shown for this kind; a state of the machine not in here is
    /// "never observed".
    pub observed: Vec<String>,
    /// Every state of the entity's skeleton, observed or not.
    pub states: Vec<String>,
    /// Every declared move of the skeleton, walked or not.
    pub transitions: Vec<Move>,
    pub counts: Vec<StateCount>,
    pub edges: Vec<EdgeWeight>,
    pub instances: Vec<Instance>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Move {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct StateCount {
    pub state: String,
    pub count: i64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct EdgeWeight {
    pub from: String,
    pub to: String,
    pub count: i64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Instance {
    pub id: String,
    pub state: String,
    /// Seconds since its last transition.
    pub age_s: Option<i64>,
    pub cause: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Step {
    pub seq: i64,
    pub at: String,
    pub from: Option<String>,
    pub to: String,
    pub cause: String,
    pub run_id: Option<i64>,
}

/// The window a caller asked for, clamped to `1..=MAX_HOURS`.
pub fn clamp_hours(hours: Option<i64>) -> i64 {
    hours.unwrap_or(DEFAULT_HOURS).clamp(1, MAX_HOURS)
}

fn age_s(now: DateTime<Utc>, at: &str) -> Option<i64> {
    let then = DateTime::parse_from_rfc3339(at).ok()?;
    Some((now - then.with_timezone(&Utc)).num_seconds().max(0))
}

const LATEST: &str = "t.seq = (SELECT MAX(seq) FROM state_transitions \
     WHERE entity_kind = t.entity_kind AND entity_id = t.entity_id)";

pub async fn collect(pool: &SqlitePool, hours: i64) -> sqlx::Result<Live> {
    let hours = clamp_hours(Some(hours));
    // `seq` first, so a count is never older than its `seq`.
    let seq: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM state_transitions")
        .fetch_one(pool)
        .await?;
    let now = Utc::now();
    let since = (now - Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Micros, false);

    let mut kinds: Vec<(String, Vec<String>)> = ENTITIES
        .iter()
        .map(|(kind, tables)| {
            (
                (*kind).to_string(),
                tables.iter().map(|t| (*t).to_string()).collect(),
            )
        })
        .collect();
    let logged: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT entity_kind FROM state_transitions ORDER BY entity_kind",
    )
    .fetch_all(pool)
    .await?;
    for kind in logged {
        if !kinds.iter().any(|(known, _)| *known == kind) {
            kinds.push((kind, Vec::new()));
        }
    }

    let mut entities = Vec::with_capacity(kinds.len());
    for (kind, tables) in kinds {
        entities.push(entity(pool, kind, tables, &since, now).await?);
    }
    Ok(Live {
        hours,
        seq,
        entities,
    })
}

async fn entity(
    pool: &SqlitePool,
    kind: String,
    tables: Vec<String>,
    since: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Entity> {
    let observed: Vec<String> = sqlx::query_scalar(
        "SELECT to_state FROM state_transitions WHERE entity_kind = ?1
         UNION
         SELECT from_state FROM state_transitions WHERE entity_kind = ?1 AND from_state IS NOT NULL
         ORDER BY 1",
    )
    .bind(&kind)
    .fetch_all(pool)
    .await?;
    // `LATEST` is a constant of this file, never user input.
    let counts: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT t.to_state, COUNT(*) FROM state_transitions t
          WHERE t.entity_kind = ? AND {LATEST} GROUP BY t.to_state ORDER BY t.to_state"
    )))
    .bind(&kind)
    .fetch_all(pool)
    .await?;
    let edges: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT from_state, to_state, COUNT(*) FROM state_transitions
          WHERE entity_kind = ? AND from_state IS NOT NULL AND at >= ?
          GROUP BY from_state, to_state ORDER BY from_state, to_state",
    )
    .bind(&kind)
    .bind(since)
    .fetch_all(pool)
    .await?;
    let instances: Vec<(String, String, String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT t.entity_id, t.to_state, t.at, t.cause FROM state_transitions t
          WHERE t.entity_kind = ? AND {LATEST} ORDER BY t.seq DESC LIMIT ?"
        )))
        .bind(&kind)
        .bind(MAX_INSTANCES)
        .fetch_all(pool)
        .await?;
    let (states, transitions) = skeleton_of(&kind, &tables);
    Ok(Entity {
        kind,
        tables,
        observed,
        states,
        transitions,
        counts: counts
            .into_iter()
            .map(|(state, count)| StateCount { state, count })
            .collect(),
        edges: edges
            .into_iter()
            .map(|(from, to, count)| EdgeWeight { from, to, count })
            .collect(),
        instances: instances
            .into_iter()
            .map(|(id, state, at, cause)| Instance {
                id,
                state,
                age_s: age_s(now, &at),
                cause,
            })
            .collect(),
    })
}

/// The steps one instance took, oldest first (at most the newest `MAX_STEPS`).
pub async fn path(pool: &SqlitePool, kind: &str, id: &str) -> sqlx::Result<Vec<Step>> {
    type PathRow = (i64, String, Option<String>, String, String, Option<i64>);
    let rows: Vec<PathRow> = sqlx::query_as(
        "SELECT seq, at, from_state, to_state, cause, run_id FROM state_transitions
          WHERE entity_kind = ? AND entity_id = ? ORDER BY seq DESC LIMIT ?",
    )
    .bind(kind)
    .bind(id)
    .bind(MAX_STEPS)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .rev()
        .map(|(seq, at, from, to, cause, run_id)| Step {
            seq,
            at,
            from,
            to,
            cause,
            run_id,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transition::record;

    async fn pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn of<'a>(live: &'a Live, kind: &str) -> &'a Entity {
        live.entities.iter().find(|e| e.kind == kind).unwrap()
    }

    #[tokio::test]
    async fn counts_follow_each_instances_latest_state() {
        let pool = pool().await;
        record(&pool, "run", 1, None, "running", "start", None)
            .await
            .unwrap();
        record(&pool, "run", 2, None, "running", "start", None)
            .await
            .unwrap();
        record(&pool, "run", 1, Some("running"), "completed", "done", None)
            .await
            .unwrap();
        let live = collect(&pool, 24).await.unwrap();
        let run = of(&live, "run");
        let count = |state: &str| {
            run.counts
                .iter()
                .find(|c| c.state == state)
                .map_or(0, |c| c.count)
        };
        assert_eq!((count("running"), count("completed")), (1, 1));
        let two = run.instances.iter().find(|i| i.id == "2").unwrap();
        assert_eq!(
            (two.state.as_str(), two.cause.as_str()),
            ("running", "start")
        );
        assert!(two.age_s.is_some());
        assert_eq!(live.seq, 3);
    }

    #[tokio::test]
    async fn edge_weights_only_count_the_window() {
        let pool = pool().await;
        sqlx::query(
            "INSERT INTO state_transitions (at, entity_kind, entity_id, from_state, to_state, cause)
             VALUES ('2000-01-01T00:00:00+00:00', 'vcs_request', '9', 'queued', 'running', 'old')",
        )
        .execute(&pool)
        .await
        .unwrap();
        record(
            &pool,
            "vcs_request",
            10,
            Some("queued"),
            "running",
            "claim",
            None,
        )
        .await
        .unwrap();
        record(&pool, "vcs_request", 10, None, "queued", "admit", None)
            .await
            .unwrap();
        let live = collect(&pool, 1).await.unwrap();
        let edges = &of(&live, "vcs_request").edges;
        assert_eq!(
            edges,
            &[EdgeWeight {
                from: "queued".into(),
                to: "running".into(),
                count: 1
            }]
        );
    }

    #[tokio::test]
    async fn an_unrecorded_entity_is_still_answered_with_nothing_observed() {
        let pool = pool().await;
        record(&pool, "run", 1, None, "running", "start", None)
            .await
            .unwrap();
        let live = collect(&pool, 24).await.unwrap();
        let claim = of(&live, "task_claim");
        assert!(claim.observed.is_empty() && claim.counts.is_empty());
        assert_eq!(claim.tables, ["task_claims"]);
        assert_eq!(of(&live, "run").observed, ["running"]);
    }

    #[tokio::test]
    async fn every_entity_serves_its_whole_skeleton() {
        let pool = pool().await;
        let live = collect(&pool, 24).await.unwrap();
        for (kind, _) in ENTITIES {
            assert!(!of(&live, kind).states.is_empty(), "{kind} has no states");
        }
        for kind in ["tree_branch", "postgate", "chat_ask"] {
            assert!(
                !of(&live, kind).transitions.is_empty(),
                "{kind} has no moves"
            );
        }
        assert_eq!(
            of(&live, "chat_ask").states,
            ["pending", "answered", "expired"]
        );
        assert!(of(&live, "postgate").states.contains(&"bisect".to_string()));
    }

    #[tokio::test]
    async fn a_kind_the_table_does_not_list_is_still_shown() {
        let pool = pool().await;
        record(&pool, "mystery", 1, None, "x", "c", None)
            .await
            .unwrap();
        let live = collect(&pool, 24).await.unwrap();
        assert!(of(&live, "mystery").tables.is_empty());
    }

    #[tokio::test]
    async fn observed_includes_states_only_seen_as_a_source() {
        let pool = pool().await;
        record(
            &pool,
            "run",
            1,
            Some("awaiting_approval"),
            "running",
            "resume",
            None,
        )
        .await
        .unwrap();
        let live = collect(&pool, 24).await.unwrap();
        assert_eq!(of(&live, "run").observed, ["awaiting_approval", "running"]);
    }

    #[tokio::test]
    async fn the_path_is_one_instances_steps_oldest_first() {
        let pool = pool().await;
        record(&pool, "run", 1, None, "running", "start", None)
            .await
            .unwrap();
        record(&pool, "run", 2, None, "running", "start", None)
            .await
            .unwrap();
        record(
            &pool,
            "run",
            1,
            Some("running"),
            "completed",
            "done",
            Some(1),
        )
        .await
        .unwrap();
        let steps = path(&pool, "run", "1").await.unwrap();
        let moves: Vec<_> = steps
            .iter()
            .map(|s| (s.from.as_deref(), s.to.as_str()))
            .collect();
        assert_eq!(moves, [(None, "running"), (Some("running"), "completed")]);
        assert_eq!(steps[1].cause, "done");
        assert_eq!(steps[1].run_id, Some(1));
        assert!(path(&pool, "run", "404").await.unwrap().is_empty());
    }

    #[test]
    fn hours_are_clamped() {
        assert_eq!(clamp_hours(None), DEFAULT_HOURS);
        assert_eq!(clamp_hours(Some(0)), 1);
        assert_eq!(clamp_hours(Some(1_000_000)), MAX_HOURS);
    }
}
