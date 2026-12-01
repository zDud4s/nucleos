//! One exam round: the same sample of tasks answered by the area's subject agent with and without
//! the principle on trial, scored mechanically and written one result row at a time.

use sqlx::SqlitePool;

use super::{
    CodeExec, EXAM_K, EXAM_PROTOCOL_VERSION, Scored, TaskKind, live_tasks, retire_task, score_task,
    valid_result_sql,
};
use crate::area::{AREA_PRINCIPLE_CHARS, AREA_TRIAL_CAP};
use crate::state::AppState;

/// The principle on trial, as the "with" condition shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Principle {
    pub id: i64,
    pub title: String,
    pub body: String,
}

impl Principle {
    /// The single line the "with" condition adds to the agent's own prompt.
    fn line(&self) -> String {
        let body: String = self.body.chars().take(AREA_PRINCIPLE_CHARS).collect();
        format!("Principle: {}. {}", self.title, body)
    }
}

pub struct ExamOutput {
    pub text: String,
    pub run_id: Option<i64>,
}

#[async_trait::async_trait]
pub trait ExamRunner: Send + Sync {
    /// One agent answer to `task_prompt` as `subject` (agent id), with `principle` appended to the agent's own
    /// prompt when `Some`. `Err` = the run could not complete (infrastructure), never a bad answer.
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String>;
}

/// The production runner: every answer is a plan-only run of the subject agent in an empty folder.
pub struct RunExamRunner<'a> {
    pub state: &'a AppState,
}

#[async_trait::async_trait]
impl ExamRunner for RunExamRunner<'_> {
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        use crate::agents::launch::{Pins, resolve_agent_launch};
        use crate::execution::runs::create_run_inner;

        let mut agent = crate::agent::get(&self.state.pool, subject)
            .await
            .map_err(|e| format!("the subject agent cannot be read: {e}"))?
            .ok_or_else(|| format!("the subject agent {subject} is gone"))?;
        if let Some(p) = principle {
            agent.prompt.push_str("\n\n");
            agent.prompt.push_str(&p.line());
        }
        let pins = Pins {
            engine: agent.engine.clone(),
            model: agent.model.clone(),
        };
        let launch = resolve_agent_launch(self.state, &agent, pins, task_prompt, "", None)
            .await
            .map_err(|e| e.to_string())?;
        let dir = crate::sandbox::empty_dir::unique_empty_run_dir("exam")
            .ok_or_else(|| "no empty folder for the exam run".to_string())?;
        let created = create_run_inner(
            self.state,
            launch.prompt,
            None,
            Some(dir.to_string_lossy().into_owned()),
            "shadow",
            false,
        )
        .await;
        let result = match created {
            Ok(run_id) => crate::area::agent_run::wait_for_reply(self.state, run_id)
                .await
                .map(|text| ExamOutput {
                    text,
                    run_id: Some(run_id),
                })
                .map_err(|e| match e {
                    crate::area::agent_run::AgentRunError::Deferred(m)
                    | crate::area::agent_run::AgentRunError::Failed(m) => m,
                }),
            Err(e) => Err(e.to_string()),
        };
        crate::sandbox::empty_dir::remove_run_dir(&dir);
        result
    }
}

/// The agent of the area with the most runs (team items + loadouts); ties go to the smallest id. A
/// package agent always wins over any other agent of the area; the fallback to a non-package agent
/// serves recruited areas, which have no package agent. `None` = the area cannot be examined.
pub async fn exam_subject(pool: &SqlitePool, area: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT a.id FROM agents a
         WHERE a.area = ?
         ORDER BY (a.source = 'package') DESC,
                  (SELECT COUNT(*) FROM team_items ti WHERE ti.agent_id = a.id AND ti.run_id IS NOT NULL)
                + (SELECT COUNT(*) FROM run_loadout l WHERE l.agent_id = a.id) DESC,
                  a.id ASC
         LIMIT 1",
    )
    .bind(area)
    .fetch_optional(pool)
    .await
}

/// The oldest `AREA_TRIAL_CAP` active trial rows of the area (by id): the rows being examined.
pub async fn in_flight(pool: &SqlitePool, area: &str) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM knowledge
         WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 1
         ORDER BY id LIMIT ?",
    )
    .bind(area)
    .bind(AREA_TRIAL_CAP)
    .fetch_all(pool)
    .await
}

/// The round `run_round` works on: the newest one while it holds fewer than `2 x k` rows, else the next.
async fn current_round(pool: &SqlitePool, knowledge_id: i64, k: usize) -> sqlx::Result<i64> {
    // Only valid rows count: invalidated rows are history, so the round numbering restarts logically.
    let newest: Option<(i64, i64)> = sqlx::query_as(concat!(
        "SELECT round, COUNT(*) FROM area_exam_results WHERE knowledge_id = ? AND ",
        valid_result_sql!(),
        " GROUP BY round ORDER BY round DESC LIMIT 1"
    ))
    .bind(knowledge_id)
    .fetch_optional(pool)
    .await?;
    Ok(match newest {
        None => 1,
        Some((round, rows)) if rows < 2 * k as i64 => round,
        Some((round, _)) => round + 1,
    })
}

/// `k` live tasks for the row's current round: least used first (results of earlier rounds only, so the
/// order never moves while a round is in progress), then by id, skipping tasks the row has already seen
/// when at least `k` others remain. Deterministic.
pub async fn sample_tasks(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
    k: usize,
) -> sqlx::Result<Vec<i64>> {
    let round = current_round(pool, knowledge_id, k).await?;
    let ordered: Vec<i64> = sqlx::query_scalar(concat!(
        "SELECT t.id FROM area_exam_tasks t
         LEFT JOIN area_exam_results r ON r.task_id = t.id AND r.round < ? AND ",
        valid_result_sql!("r"),
        " WHERE t.area = ? AND t.retired_at IS NULL
         GROUP BY t.id
         ORDER BY COUNT(r.id) ASC, t.id ASC"
    ))
    .bind(round)
    .bind(area)
    .fetch_all(pool)
    .await?;
    let seen: Vec<i64> = sqlx::query_scalar(concat!(
        "SELECT DISTINCT task_id FROM area_exam_results WHERE knowledge_id = ? AND round < ? AND ",
        valid_result_sql!()
    ))
    .bind(knowledge_id)
    .bind(round)
    .fetch_all(pool)
    .await?;
    let unseen: Vec<i64> = ordered
        .iter()
        .copied()
        .filter(|id| !seen.contains(id))
        .collect();
    let pool_of = if unseen.len() >= k { unseen } else { ordered };
    Ok(pool_of.into_iter().take(k).collect())
}

#[derive(Debug)]
pub enum RoundOutcome {
    Finished {
        round: i64,
    },
    /// No exam is possible yet: too few live tasks, no subject agent, or the row is gone.
    Waiting,
    /// A run or a score hit an infrastructure failure; rows written so far are kept.
    Infra(String),
}

async fn load_principle(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Principle>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(title, body)| Principle { id, title, body }))
}

/// Runs the missing (task, condition) pairs of the next round of `knowledge_id`; writes one result row per
/// pair as soon as it is scored. A round is finished when it has `2 x EXAM_K` result rows.
pub async fn run_round(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    knowledge_id: i64,
) -> sqlx::Result<RoundOutcome> {
    if live_tasks(pool, area).await?.len() < EXAM_K {
        return Ok(RoundOutcome::Waiting);
    }
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(RoundOutcome::Waiting);
    };
    let Some(principle) = load_principle(pool, knowledge_id).await? else {
        return Ok(RoundOutcome::Waiting);
    };

    let round = current_round(pool, knowledge_id, EXAM_K).await?;
    // A resumed round keeps the tasks that already have rows and fills up to k from the same order.
    let mut tasks: Vec<i64> = sqlx::query_scalar(concat!(
        "SELECT DISTINCT task_id FROM area_exam_results WHERE knowledge_id = ? AND round = ? AND ",
        valid_result_sql!()
    ))
    .bind(knowledge_id)
    .bind(round)
    .fetch_all(pool)
    .await?;
    if tasks.len() < EXAM_K {
        for id in sample_tasks(pool, area, knowledge_id, EXAM_K).await? {
            if tasks.len() < EXAM_K && !tasks.contains(&id) {
                tasks.push(id);
            }
        }
    }
    tasks.sort_unstable();

    // A coding task cannot be scored where the sandboxed run is unavailable: wait before any agent
    // run is spent, not after (an Infra outcome would re-run the missing pairs on every attempt).
    if !exec.available() {
        for task_id in &tasks {
            let kind: Option<String> =
                sqlx::query_scalar("SELECT kind FROM area_exam_tasks WHERE id = ?")
                    .bind(task_id)
                    .fetch_optional(pool)
                    .await?;
            if kind.as_deref().and_then(TaskKind::parse) == Some(TaskKind::Coding) {
                return Ok(RoundOutcome::Waiting);
            }
        }
    }

    for task_id in tasks {
        let row: Option<(String, String, String)> =
            sqlx::query_as("SELECT kind, prompt, answer_key FROM area_exam_tasks WHERE id = ?")
                .bind(task_id)
                .fetch_optional(pool)
                .await?;
        let Some((kind, prompt, key)) = row else {
            continue;
        };
        let parsed =
            TaskKind::parse(&kind).zip(serde_json::from_str::<serde_json::Value>(&key).ok());
        let Some((kind, key)) = parsed else {
            retire_task(pool, task_id, "broken_key").await?;
            return Ok(RoundOutcome::Infra(format!(
                "task {task_id} has an unreadable key"
            )));
        };
        for (condition, with) in [("with", true), ("without", false)] {
            let done: Option<i64> = sqlx::query_scalar(concat!(
                "SELECT id FROM area_exam_results
                 WHERE knowledge_id = ? AND task_id = ? AND round = ? AND condition = ? AND ",
                valid_result_sql!()
            ))
            .bind(knowledge_id)
            .bind(task_id)
            .bind(round)
            .bind(condition)
            .fetch_optional(pool)
            .await?;
            if done.is_some() {
                continue;
            }
            let output = match runner
                .run(&subject, with.then_some(&principle), &prompt)
                .await
            {
                Ok(output) => output,
                Err(why) => return Ok(RoundOutcome::Infra(why)),
            };
            let score = match score_task(kind, &key, &output.text, exec).await {
                Scored::Score(s) => s,
                Scored::Infra(why) => return Ok(RoundOutcome::Infra(why)),
            };
            sqlx::query(
                "INSERT INTO area_exam_results
                   (knowledge_id, task_id, round, condition, score, run_id, created_at,
                    protocol_version)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(knowledge_id)
            .bind(task_id)
            .bind(round)
            .bind(condition)
            .bind(score)
            .bind(output.run_id)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(EXAM_PROTOCOL_VERSION)
            .execute(pool)
            .await?;
        }
    }
    Ok(RoundOutcome::Finished { round })
}
