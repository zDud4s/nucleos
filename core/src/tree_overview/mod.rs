//! The trees overview: one read-only, structured view of every open tree (and the ones finished in
//! the last week) for the shell's Trees screen. Spec 2026-11-28 sections 4.4 and 5 (d)(g)(h)(i).
//!
//! Data only: the shell composes the strings. Sentences written by agents and owner sentences are
//! passed through as written; the only text this module shapes is the old-tree title fallback and
//! the shortened question, both of which the spec asks the daemon for.
//!
//! Per tree: `id`, `title` (+ `title_is_fallback`), `purpose`, `state`, `cost`, `waiting` (the open
//! decisions of the decision store, oldest first, the same set `GET /trees/{id}` calls
//! `open_decisions`), `branches` and `timeline` (the newest journal entries of the whole tree).
//! Per branch: `name`, `state`, `node_id`, the three owner sentences of the branch's latest closed
//! node (null until one closed with them), `gates` (a summary) and `timeline`.
//!
//! Read-only: this module writes nothing and owns no SQL table; it reads `tree_jobs`, `decisions`,
//! `work_nodes`, the `tree_run_costs` view and, through `tree_journal`, the journal.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::tree_journal::briefing::{JobInfo, OpenDecision, human_duration, load_jobs, shorten};
use crate::tree_journal::{Entry, list_tree};

/// How long a finished tree stays in the overview, in days.
pub const FINISHED_VISIBLE_DAYS: i64 = 7;
/// Longest question shown on a waiting card, in characters.
pub const QUESTION_SHORT: usize = 160;
/// Longest gate failure line shown in a gate summary, in characters.
pub const GATE_LINE_SHORT: usize = 200;
/// Newest journal entries kept per tree and per branch.
pub const TIMELINE_LEN: usize = 8;

/// Branch `extra` key a fence refusal leaves (`tree_job::path_fence::REFUSAL`, private there). A
/// branch parked on its decision with this key set is waiting on a widen request.
const FENCE_REFUSAL_KEY: &str = "fence_refusal";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cost {
    pub runs: i64,
    pub usd: f64,
    pub unmeasured_runs: i64,
}

/// One open decision the owner is being waited on for.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Waiting {
    pub decision_id: String,
    /// Decision creation time, RFC 3339 as stored.
    pub since: String,
    pub wait_secs: i64,
    pub wait_human: String,
    /// The question, whitespace-flattened and shortened to [`QUESTION_SHORT`] characters.
    pub question: String,
    /// True when the branch is parked on a fence refusal, so the answer can widen its paths.
    pub is_widen_request: bool,
    pub branch: Option<String>,
    pub node_id: Option<String>,
}

/// The gates of a branch in one glance.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GateSummary {
    pub total: usize,
    pub green: usize,
    /// Status of the newest gate, if any ran.
    pub last_status: Option<String>,
    pub last_at: Option<String>,
    /// First line of the newest gate's `failure_digest`, shortened; only when it is not green.
    pub last_failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BranchOverview {
    pub name: String,
    pub state: Option<String>,
    pub node_id: Option<String>,
    pub purpose: Option<String>,
    pub what_it_did: Option<String>,
    pub what_changes_for_you: Option<String>,
    pub gates: GateSummary,
    pub timeline: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TreeOverview {
    pub id: String,
    pub title: String,
    /// True for an old tree with no stored title: `title` is its id plus a shortened goal.
    pub title_is_fallback: bool,
    pub purpose: Option<String>,
    pub state: String,
    pub created_at: String,
    pub cost: Cost,
    pub waiting_on_owner: bool,
    pub waiting: Vec<Waiting>,
    pub branches: Vec<BranchOverview>,
    pub timeline: Vec<Entry>,
}

/// The gate summary of a branch's manifest `gates` array (read loosely: entries are free JSON).
pub fn gate_summary(gates: &[Value]) -> GateSummary {
    let status = |g: &Value| g.get("status").and_then(Value::as_str).map(str::to_owned);
    let last = gates.last();
    let last_status = last.and_then(status);
    let last_failure = last
        .filter(|_| last_status.as_deref() != Some("green"))
        .and_then(|g| g.get("failure_digest").and_then(Value::as_str))
        .and_then(|d| d.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(|l| shorten(l, GATE_LINE_SHORT));
    GateSummary {
        total: gates.len(),
        green: gates
            .iter()
            .filter(|g| status(g).as_deref() == Some("green"))
            .count(),
        last_status,
        last_at: last
            .and_then(|g| g.get("at"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        last_failure,
    }
}

fn waiting_of(job: &JobInfo, d: &OpenDecision, now: DateTime<Utc>) -> Waiting {
    let parked_on = job.branches().into_iter().find(|(_, b)| {
        b.pointer("/park/decision_id").and_then(Value::as_str) == Some(d.id.as_str())
    });
    // Same rule as `GET /trees/{id}`: the branch parked on the decision, else the one bound to its node.
    let bound = || {
        d.node_id.as_deref().and_then(|n| {
            job.branches()
                .into_iter()
                .find(|(_, b)| node_of(b) == Some(n))
        })
    };
    let found = parked_on.or_else(bound);
    let secs = crate::tree_journal::briefing::wait_secs(&d.at, now);
    Waiting {
        decision_id: d.id.clone(),
        since: d.at.clone(),
        wait_secs: secs,
        wait_human: human_duration(secs),
        question: shorten(&d.question, QUESTION_SHORT),
        is_widen_request: parked_on.is_some_and(|(_, b)| b.get(FENCE_REFUSAL_KEY).is_some()),
        branch: found.map(|(name, _)| name.to_owned()),
        node_id: d.node_id.clone(),
    }
}

fn node_of(branch: &Value) -> Option<&str> {
    branch.get("node_id").and_then(Value::as_str)
}

type Sentences = (Option<String>, Option<String>, Option<String>);

/// The owner sentences of the latest closed node of a branch: its bound node and every node the
/// branch's journal names, newest `closed_at` first, the first that has the sentences.
async fn latest_sentences(
    pool: &SqlitePool,
    tree_id: &str,
    branch: &str,
    bound: Option<&str>,
) -> sqlx::Result<Sentences> {
    let row: Option<Sentences> = sqlx::query_as(
        "SELECT purpose, what_it_did, what_changes_for_you FROM work_nodes \
         WHERE closed_at IS NOT NULL \
           AND (purpose IS NOT NULL OR what_it_did IS NOT NULL OR what_changes_for_you IS NOT NULL) \
           AND (id = ?3 OR id IN (SELECT node_id FROM tree_journal \
                WHERE tree_job_id = ?1 AND branch = ?2 AND node_id IS NOT NULL)) \
         ORDER BY closed_at DESC, id DESC LIMIT 1",
    )
    .bind(tree_id)
    .bind(branch)
    .bind(bound)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or((None, None, None)))
}

fn tail(entries: impl Iterator<Item = Entry>, keep: usize) -> Vec<Entry> {
    let all: Vec<Entry> = entries.collect();
    let skip = all.len().saturating_sub(keep);
    all.into_iter().skip(skip).collect()
}

async fn tree_overview(
    pool: &SqlitePool,
    job: &JobInfo,
    decisions: &[OpenDecision],
    now: DateTime<Utc>,
) -> sqlx::Result<TreeOverview> {
    let (title, has_title) = job.title();
    let waiting: Vec<Waiting> = if job.is_finished() {
        Vec::new()
    } else {
        decisions
            .iter()
            .filter(|d| d.tree_id == job.id)
            .map(|d| waiting_of(job, d, now))
            .collect()
    };
    let cost: Option<(i64, Option<f64>, i64)> = sqlx::query_as(
        "SELECT runs, measured_usd, unmeasured_runs FROM tree_run_costs \
         WHERE root_id = (SELECT root_node_id FROM tree_jobs WHERE id = ?1)",
    )
    .bind(&job.id)
    .fetch_optional(pool)
    .await?;
    let (runs, usd, unmeasured_runs) = cost.unwrap_or((0, None, 0));

    let journal = list_tree(pool, &job.id).await?;
    let mut branches = Vec::new();
    for (name, branch) in job.branches() {
        let (purpose, what_it_did, what_changes_for_you) =
            latest_sentences(pool, &job.id, name, node_of(branch)).await?;
        let gates = branch
            .get("gates")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, Clone::clone);
        branches.push(BranchOverview {
            name: name.to_owned(),
            state: branch
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_owned),
            node_id: node_of(branch).map(str::to_owned),
            purpose,
            what_it_did,
            what_changes_for_you,
            gates: gate_summary(&gates),
            timeline: tail(
                journal.iter().filter(|e| e.branch == name).cloned(),
                TIMELINE_LEN,
            ),
        });
    }
    Ok(TreeOverview {
        id: job.id.clone(),
        title,
        title_is_fallback: !has_title,
        purpose: job.purpose.clone(),
        state: job.state.clone(),
        created_at: job.created_at.clone(),
        cost: Cost {
            runs,
            usd: usd.unwrap_or(0.0),
            unmeasured_runs,
        },
        waiting_on_owner: !waiting.is_empty(),
        waiting,
        branches,
        timeline: tail(journal.into_iter(), TIMELINE_LEN),
    })
}

/// The overview at `now`: open trees plus those finished within [`FINISHED_VISIBLE_DAYS`], oldest
/// first. `now` is a parameter so a test can fix the clock.
pub async fn build(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<Vec<TreeOverview>> {
    let jobs = load_jobs(pool).await?;
    let decisions = crate::tree_journal::briefing::open_decisions(pool).await?;
    let cutoff = now - Duration::days(FINISHED_VISIBLE_DAYS);
    let mut out = Vec::new();
    for job in &jobs {
        if job.is_finished() && !job.finished_at().is_some_and(|t| t >= cutoff) {
            continue;
        }
        out.push(tree_overview(pool, job, &decisions, now).await?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_journal::{Fact, Kind, append};
    use serde_json::json;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    async fn job(pool: &SqlitePool, id: &str, goal: &str, title: Option<&str>, manifest: &Value) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at, title) \
             VALUES (?1, ?1, ?2, 'running', ?3, '2026-11-27T00:00:00Z', '2026-11-27T00:00:00Z', ?4)",
        )
        .bind(id)
        .bind(goal)
        .bind(manifest.to_string())
        .bind(title)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn decision(
        pool: &SqlitePool,
        id: &str,
        tree: &str,
        node: &str,
        question: &str,
        when: &str,
    ) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, at, status) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'open')",
        )
        .bind(id)
        .bind(tree)
        .bind(node)
        .bind(question)
        .bind(when)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_old_tree_without_a_title_falls_back_to_its_id_and_a_short_goal() {
        let pool = crate::testdb::fresh_pool().await;
        let long_goal = format!("Make runs cheaper. {}", "detail ".repeat(60));
        job(
            &pool,
            "p1-lean-runs",
            &long_goal,
            None,
            &json!({"branches": {}}),
        )
        .await;
        job(
            &pool,
            "new",
            "technical goal",
            Some("Cheaper runs"),
            &json!({}),
        )
        .await;
        let trees = build(&pool, at("2026-11-28T12:00:00Z")).await.unwrap();
        let old = trees.iter().find(|t| t.id == "p1-lean-runs").unwrap();
        assert!(old.title_is_fallback);
        assert!(old.title.starts_with("p1-lean-runs"), "{}", old.title);
        assert!(old.title.contains("Make runs cheaper."));
        assert!(old.title.chars().count() < long_goal.chars().count());
        assert!(old.purpose.is_none());
        assert!(!old.waiting_on_owner);
        let new = trees.iter().find(|t| t.id == "new").unwrap();
        assert!(!new.title_is_fallback);
        assert_eq!(new.title, "Cheaper runs");
    }

    #[tokio::test]
    async fn waiting_carries_since_question_decision_id_and_the_widen_flag() {
        let pool = crate::testdb::fresh_pool().await;
        let manifest = json!({"branches": {
            "fence": {"node_id": "n1", "state": "parked", "fence_refusal": "outside paths",
                      "park": {"decision_id": "d-widen"}},
            "plain": {"node_id": "n2", "state": "running"},
        }});
        job(&pool, "t1", "g", Some("T"), &manifest).await;
        let long_q = format!("May I touch core/src/x.rs? {}", "why ".repeat(100));
        decision(
            &pool,
            "d-widen",
            "t1",
            "n1",
            &long_q,
            "2026-11-27T19:00:00Z",
        )
        .await;
        decision(
            &pool,
            "d-plain",
            "t1",
            "n2",
            "Which way?",
            "2026-11-27T20:00:00Z",
        )
        .await;
        let trees = build(&pool, at("2026-11-28T12:00:00Z")).await.unwrap();
        let t = &trees[0];
        assert!(t.waiting_on_owner);
        assert_eq!(t.waiting.len(), 2);
        let w = &t.waiting[0];
        assert_eq!(w.decision_id, "d-widen");
        assert_eq!(w.since, "2026-11-27T19:00:00Z");
        assert_eq!(w.wait_secs, 17 * 3600);
        assert_eq!(w.wait_human, "17 h");
        assert!(w.is_widen_request);
        assert_eq!(w.branch.as_deref(), Some("fence"));
        assert!(w.question.chars().count() <= QUESTION_SHORT + 3);
        assert!(w.question.ends_with("..."));
        let p = &t.waiting[1];
        assert!(!p.is_widen_request);
        assert_eq!(p.question, "Which way?");
        assert_eq!(p.branch.as_deref(), Some("plain"));
        // An answered decision no longer waits.
        sqlx::query("UPDATE decisions SET status = 'answered' WHERE id IN ('d-widen', 'd-plain')")
            .execute(&pool)
            .await
            .unwrap();
        let trees = build(&pool, at("2026-11-28T12:00:00Z")).await.unwrap();
        assert!(!trees[0].waiting_on_owner);
    }

    #[tokio::test]
    async fn a_branch_shows_the_sentences_of_its_latest_closed_node_gates_and_timeline() {
        let pool = crate::testdb::fresh_pool().await;
        let manifest = json!({"branches": {"api": {"node_id": "n2", "state": "green", "gates": [
            {"status": "red", "at": "t0", "failure_digest": "\n  first line\nsecond"},
            {"status": "green", "at": "t1"},
        ]}}});
        job(&pool, "t1", "g", Some("T"), &manifest).await;
        for (id, closed, what) in [
            ("n1", "2026-11-27T01:00:00Z", "old"),
            ("n2", "2026-11-27T02:00:00Z", "new"),
        ] {
            sqlx::query(
                "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, created_at, updated_at, \
                 closed_at, purpose, what_it_did, what_changes_for_you) \
                 VALUES (?1, 't1', 1, 'leaf', 't', 'g', 'done', 'x', 'x', ?2, 'why', ?3, 'nothing')",
            )
            .bind(id)
            .bind(closed)
            .bind(what)
            .execute(&pool)
            .await
            .unwrap();
        }
        for n in 0..10 {
            append(
                &pool,
                Fact {
                    tree_job_id: "t1",
                    branch: "api",
                    node_id: Some("n1"),
                    kind: Kind::Note,
                    author: "n1",
                    text: &format!("entry {n}"),
                    payload: None,
                },
            )
            .await
            .unwrap();
        }
        let trees = build(&pool, at("2026-11-28T12:00:00Z")).await.unwrap();
        let b = &trees[0].branches[0];
        assert_eq!(b.what_it_did.as_deref(), Some("new"));
        assert_eq!(b.purpose.as_deref(), Some("why"));
        assert_eq!(b.gates.total, 2);
        assert_eq!(b.gates.green, 1);
        assert_eq!(b.gates.last_status.as_deref(), Some("green"));
        assert_eq!(b.gates.last_failure, None);
        assert_eq!(b.timeline.len(), TIMELINE_LEN);
        assert_eq!(b.timeline.last().unwrap().text, "entry 9");
        assert_eq!(trees[0].timeline.len(), TIMELINE_LEN);
    }

    #[test]
    fn a_red_gate_shows_the_first_line_of_its_failure() {
        let s = gate_summary(&[json!({"status": "red", "failure_digest": "\n boom here \nmore"})]);
        assert_eq!(s.last_failure.as_deref(), Some("boom here"));
        assert_eq!((s.total, s.green), (1, 0));
        assert_eq!(gate_summary(&[]).last_status, None);
    }
}
