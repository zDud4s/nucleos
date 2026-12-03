//! One exam round: the same sample of tasks answered by the area's subject agent with and without
//! the principle on trial, scored mechanically and written one result row at a time.

use sqlx::SqlitePool;

use super::{
    CodeExec, EXAM_K, EXAM_PROTOCOL_VERSION, Scored, TaskKind, context_hash, live_tasks,
    retire_task, score_task,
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
    pub(crate) fn line(&self) -> String {
        let body: String = self.body.chars().take(AREA_PRINCIPLE_CHARS).collect();
        format!("Principle: {}. {}", self.title, body)
    }
}

/// What one answer was run with; written next to its result row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LaunchAudit {
    pub subject: String,
    pub principle_id: Option<i64>,
    pub principle_hash: Option<String>,
    pub runner: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub prompt_hash: String,
    /// Hash of everything the subject saw except the principle line; equal across a fair pair.
    pub context_hash: String,
}

/// The engine the pair's first answer ran on; the second answer is pinned to it, with no router fallback.
#[derive(Debug, Clone, PartialEq)]
pub struct PairPin {
    pub runner: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

pub struct ExamOutput {
    pub text: String,
    pub run_id: Option<i64>,
    /// `None` for a runner that does not launch real runs.
    pub audit: Option<LaunchAudit>,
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

    /// Like [`run`](Self::run), on the engine `pin` names when `Some`. A runner that launches no real run
    /// has no engine to pin and ignores it.
    async fn run_pinned(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
        _pin: Option<&PairPin>,
    ) -> Result<ExamOutput, String> {
        self.run(subject, principle, task_prompt).await
    }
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
        self.run_pinned(subject, principle, task_prompt, None).await
    }

    async fn run_pinned(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
        pin: Option<&PairPin>,
    ) -> Result<ExamOutput, String> {
        use crate::agents::launch::{Pins, resolve_agent_launch};
        use crate::engines::choice::{EngineChoice, EnginePin};
        use crate::execution::job::node_launch;
        use crate::execution::runs::{NodeLaunchRoute, create_run_routed};
        use crate::models::route_advice::RunnerKind;

        let agent = crate::agent::get(&self.state.pool, subject)
            .await
            .map_err(|e| format!("the subject agent cannot be read: {e}"))?
            .ok_or_else(|| format!("the subject agent {subject} is gone"))?;
        let pins = Pins {
            engine: agent.engine.clone(),
            model: agent.model.clone(),
        };
        // The principle is a launch input, not a mutation of the agent: the launch never reads `agent.prompt`.
        let line = principle.map(Principle::line);
        let launch = resolve_agent_launch(
            self.state,
            &agent,
            pins,
            task_prompt,
            "",
            None,
            line.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let prompt = launch.prompt.clone();
        let tool_policy = launch.tool_policy;
        let builtin_tools = launch.builtin_tools.clone();
        let mut route = node_launch(launch, None, "exam")
            .map_err(|e| e.reason().to_string())?
            .route();
        // The pair's second answer runs where the first did; an engine that cannot be had fails the
        // run (infrastructure), the router never picks another.
        if let (Some(p), None) = (pin, &route.pin) {
            let runner = RunnerKind::parse(&p.runner)
                .ok_or_else(|| format!("the pinned engine {} is unavailable", p.runner))?;
            route = NodeLaunchRoute::from_choice(EngineChoice::Pin(EnginePin {
                runner,
                model: p.model.clone(),
                effort: p.effort.clone(),
            }));
        }
        let dir = crate::sandbox::empty_dir::unique_empty_run_dir("exam")
            .ok_or_else(|| "no empty folder for the exam run".to_string())?;
        let created = create_run_routed(
            self.state,
            prompt.clone(),
            None,
            Some(dir.to_string_lossy().into_owned()),
            "shadow",
            false,
            route.clone(),
            tool_policy,
            builtin_tools,
        )
        .await;
        let result = match created {
            Ok(run_id) => {
                let reply = crate::area::agent_run::wait_for_reply(self.state, run_id).await;
                // What the router actually chose is on the run row, once the run has been routed.
                let used: sqlx::Result<Option<(Option<String>, Option<String>, Option<String>)>> =
                    sqlx::query_as("SELECT runner, model, effort FROM runs WHERE id = ?")
                        .bind(run_id)
                        .fetch_optional(&self.state.pool)
                        .await;
                match used {
                    Err(e) => Err(format!("the exam run's row cannot be read: {e}")),
                    Ok(used) => {
                        let (runner, model, effort) = used.unwrap_or_default();
                        let fixed = route.pin.as_ref();
                        // A run nothing routed (routing off, a bare runner) writes no engine to its row;
                        // it launched on the daemon's own runner and that runner's configured model
                        // (`--model` is always passed), so that is what the audit records.
                        let models = crate::config::models_config_now();
                        let runner = runner
                            .or_else(|| fixed.map(|p| p.runner.as_str().to_string()))
                            .unwrap_or_else(|| models.active_runner().to_string());
                        let model = model
                            .or_else(|| fixed.and_then(|p| p.model.clone()))
                            .or_else(|| models.model_of(&runner).map(str::to_owned));
                        reply
                            .map(|text| ExamOutput {
                                text,
                                run_id: Some(run_id),
                                audit: Some(LaunchAudit {
                                    subject: subject.to_string(),
                                    principle_id: principle.map(|p| p.id),
                                    principle_hash: line.as_deref().map(context_hash),
                                    runner: Some(runner),
                                    model,
                                    effort: effort.or_else(|| fixed.and_then(|p| p.effort.clone())),
                                    prompt_hash: context_hash(&prompt),
                                    // The principle line is appended last; a prompt it cannot be
                                    // stripped from is hashed whole, so the pair shows as skewed.
                                    context_hash: context_hash(
                                        line.as_deref()
                                            .and_then(|l| prompt.strip_suffix(&format!("\n\n{l}")))
                                            .unwrap_or(&prompt),
                                    ),
                                }),
                            })
                            .map_err(|e| match e {
                                crate::area::agent_run::AgentRunError::Deferred(m)
                                | crate::area::agent_run::AgentRunError::Failed(m) => m,
                            })
                    }
                }
            }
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

    for (task_index, task_id) in tasks.into_iter().enumerate() {
        let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT kind, prompt, answer_key, checks FROM area_exam_tasks WHERE id = ?",
        )
        .bind(task_id)
        .fetch_optional(pool)
        .await?;
        let Some((kind, prompt, key, checks)) = row else {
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
        // Both conditions of the pair run on one engine: the one a row of this pair already used
        // (a resumed round), else the one the first answer below gets routed to.
        let used: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(concat!(
            "SELECT runner, model, effort FROM area_exam_results
             WHERE knowledge_id = ? AND task_id = ? AND round = ? AND runner IS NOT NULL AND ",
            valid_result_sql!(),
            " ORDER BY id LIMIT 1"
        ))
        .bind(knowledge_id)
        .bind(task_id)
        .bind(round)
        .fetch_optional(pool)
        .await?;
        let mut pin = used.map(|(runner, model, effort)| PairPin {
            runner,
            model,
            effort,
        });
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
                .run_pinned(&subject, with.then_some(&principle), &prompt, pin.as_ref())
                .await
            {
                Ok(output) => output,
                Err(why) => return Ok(RoundOutcome::Infra(why)),
            };
            // A v2 row is a verifiable contract: no audit, or an audit without an engine, means no
            // row at all (the database trigger would refuse it anyway). Effort alone may be unset.
            let Some(audit) = output.audit.clone() else {
                return Ok(RoundOutcome::Infra(format!(
                    "task {task_id}'s {condition} answer carries no launch audit"
                )));
            };
            if audit.runner.is_none() || audit.model.is_none() {
                return Ok(RoundOutcome::Infra(format!(
                    "the engine of task {task_id}'s {condition} answer is unknown; the pair cannot be pinned"
                )));
            }
            if pin.is_none() {
                pin = audit.runner.clone().map(|runner| PairPin {
                    runner,
                    model: audit.model.clone(),
                    effort: audit.effort.clone(),
                });
            }
            let scored = score_task(kind, &key, &output.text, &prompt, checks.as_deref(), exec);
            let score = match scored.await {
                Scored::Score(s) => s,
                Scored::Graded(graded) => graded.score(),
                Scored::Infra(why) => return Ok(RoundOutcome::Infra(why)),
            };
            // INTERIM: replaced by the pair loop. The order is fixed ("with" first), the seed is
            // zero and the context hash is the prompt's.
            sqlx::query(
                "INSERT INTO area_exam_results
                   (knowledge_id, task_id, round, condition, score, run_id, created_at,
                    subject_agent_id, principle_knowledge_id, principle_hash,
                    runner, model, effort, prompt_hash, protocol_version,
                    pair_seq, pair_order, arm_pos, seed, context_hash, kind)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'with_first', ?, 0, ?, ?)",
            )
            .bind(knowledge_id)
            .bind(task_id)
            .bind(round)
            .bind(condition)
            .bind(score)
            .bind(output.run_id)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(&audit.subject)
            // The principle under test, for both conditions: the "without" answer is the baseline
            // of that very principle, only its hash stays NULL.
            .bind(knowledge_id)
            .bind(audit.principle_hash)
            .bind(audit.runner)
            .bind(audit.model)
            .bind(audit.effort)
            .bind(&audit.prompt_hash)
            .bind(EXAM_PROTOCOL_VERSION)
            .bind((round - 1) * EXAM_K as i64 + task_index as i64 + 1)
            .bind(if with { 1_i64 } else { 2 })
            .bind(&audit.prompt_hash)
            .bind(kind.as_str())
            .execute(pool)
            .await?;
        }
    }
    Ok(RoundOutcome::Finished { round })
}
