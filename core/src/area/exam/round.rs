//! The pair loop of the exam: random with/without pairs over the principle's probe tasks, graded
//! per check and written only when both arms were scored.

use sqlx::SqlitePool;

use super::{
    CodeExec, EXAM_PROTOCOL_VERSION, PairOrder, Scored, SetStatus, SprtDecision, TaskDraw,
    TaskKind, admitted_tasks, context_hash, draw_task, exam_prompt, new_pair_seed, pair_order,
    pair_verdict, parse_checks, record_infra_failure, retire_task, reuse_cap, score_task,
    set_status,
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

/// What one batch of pairs did.
#[derive(Debug, PartialEq)]
pub enum PairBatchOutcome {
    /// This many pairs were written. Fewer than asked means the batch stopped at a decision or ran
    /// out of eligible tasks.
    Ran { pairs: usize },
    /// Nothing can run yet: no subject agent, no ready task set, or no task that can be scored here.
    Waiting,
    /// Every usable task is at its reuse cap.
    Exhausted,
    /// A pair broke for a reason that says nothing about the principle; it left no result row.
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

/// `(task, distinct pairs of this principle that used it)`.
async fn task_uses(
    pool: &SqlitePool,
    knowledge_id: i64,
    tasks: &[i64],
) -> sqlx::Result<Vec<(i64, i64)>> {
    let mut uses = Vec::with_capacity(tasks.len());
    for &task_id in tasks {
        let used: i64 = sqlx::query_scalar(concat!(
            "SELECT COUNT(DISTINCT pair_seq) FROM area_exam_results
             WHERE knowledge_id = ? AND task_id = ? AND ",
            valid_result_sql!()
        ))
        .bind(knowledge_id)
        .bind(task_id)
        .fetch_one(pool)
        .await?;
        uses.push((task_id, used));
    }
    Ok(uses)
}

/// Whether no admitted task is left under the reuse cap (none admitted counts as none left).
pub async fn lacks_eligible_task(
    pool: &SqlitePool,
    _area: &str,
    knowledge_id: i64,
) -> sqlx::Result<bool> {
    let admitted = admitted_tasks(pool, knowledge_id).await?;
    let cap = reuse_cap(admitted.len());
    let uses = task_uses(pool, knowledge_id, &admitted).await?;
    Ok(uses.iter().all(|&(_, used)| used >= cap))
}

/// The admitted tasks that can be scored here: coding ones only where the sandbox is available.
async fn usable_tasks(
    pool: &SqlitePool,
    exec: &dyn CodeExec,
    admitted: &[i64],
) -> sqlx::Result<Vec<i64>> {
    let mut usable = Vec::with_capacity(admitted.len());
    for &task_id in admitted {
        let kind: String = sqlx::query_scalar("SELECT kind FROM area_exam_tasks WHERE id = ?")
            .bind(task_id)
            .fetch_one(pool)
            .await?;
        if exec.available() || TaskKind::parse(&kind) != Some(TaskKind::Coding) {
            usable.push(task_id);
        }
    }
    Ok(usable)
}

/// Runs up to `batch` pairs of one principle, stopping at an SPRT decision.
pub async fn run_pairs(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    knowledge_id: i64,
    batch: usize,
) -> sqlx::Result<PairBatchOutcome> {
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(PairBatchOutcome::Waiting);
    };
    let Some(principle) = load_principle(pool, knowledge_id).await? else {
        return Ok(PairBatchOutcome::Waiting);
    };
    if set_status(pool, knowledge_id).await? != Some(SetStatus::Ready) {
        return Ok(PairBatchOutcome::Waiting);
    }
    let mut pairs = 0;
    while pairs < batch {
        if pair_verdict(pool, knowledge_id).await? != SprtDecision::Continue {
            break;
        }
        let admitted = admitted_tasks(pool, knowledge_id).await?;
        let usable = usable_tasks(pool, exec, &admitted).await?;
        if usable.is_empty() {
            return Ok(match pairs {
                0 => PairBatchOutcome::Waiting,
                _ => PairBatchOutcome::Ran { pairs },
            });
        }
        let eligible = task_uses(pool, knowledge_id, &usable).await?;
        // The cap follows every admitted task, whether or not this platform can score it.
        let cap = reuse_cap(admitted.len());
        let TaskDraw::Task(task_id) = draw_task(&eligible, cap, new_pair_seed()) else {
            return Ok(match pairs {
                0 => PairBatchOutcome::Exhausted,
                _ => PairBatchOutcome::Ran { pairs },
            });
        };
        match one_pair(pool, runner, exec, area, &subject, &principle, task_id).await? {
            Ok(()) => pairs += 1,
            Err(why) => return Ok(PairBatchOutcome::Infra(why)),
        }
    }
    Ok(PairBatchOutcome::Ran { pairs })
}

/// One with/without pair on one task. `Err` is an infrastructure failure: no result row is written.
async fn one_pair(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    subject: &str,
    principle: &Principle,
    task_id: i64,
) -> sqlx::Result<Result<(), String>> {
    let (kind, prompt, key, checks): (String, String, String, Option<String>) =
        sqlx::query_as("SELECT kind, prompt, answer_key, checks FROM area_exam_tasks WHERE id = ?")
            .bind(task_id)
            .fetch_one(pool)
            .await?;
    let parsed = TaskKind::parse(&kind).zip(serde_json::from_str::<serde_json::Value>(&key).ok());
    let Some((kind, key)) = parsed else {
        retire_task(pool, task_id, "broken_key").await?;
        return Ok(Err(format!("task {task_id} has an unreadable key")));
    };
    // Checked before anything runs: a pair on such a task could never be graded.
    if checks.as_deref().and_then(parse_checks).is_none() {
        retire_task(pool, task_id, "broken_checks").await?;
        return Ok(Err(format!("task {task_id} has unusable checks")));
    }
    let prompt = exam_prompt(kind, &prompt);
    let seed = new_pair_seed();
    let order = pair_order(seed);
    let arms = match order {
        PairOrder::WithFirst => [true, false],
        PairOrder::WithoutFirst => [false, true],
    };

    let mut pin: Option<PairPin> = None;
    let mut done = Vec::with_capacity(2);
    for with in arms {
        let condition = if with { "with" } else { "without" };
        let ran = runner
            .run_pinned(subject, with.then_some(principle), &prompt, pin.as_ref())
            .await;
        let scored = match ran {
            Err(why) => Err(why),
            Ok(output) => match output.audit {
                None => Err("the run left no launch audit".to_string()),
                Some(audit) if audit.runner.is_none() || audit.model.is_none() => {
                    Err("the launch audit names no engine".to_string())
                }
                Some(audit)
                    if pin.as_ref().is_some_and(|p| {
                        audit.runner.as_ref() != Some(&p.runner) || audit.model != p.model
                    }) =>
                {
                    Err("the second arm drifted from the pinned engine".to_string())
                }
                Some(audit) => {
                    let scored =
                        score_task(kind, &key, &output.text, &prompt, checks.as_deref(), exec);
                    match scored.await {
                        Scored::Graded(graded) => Ok((audit, output.run_id, graded)),
                        Scored::Infra(why) => Err(why),
                        Scored::Score(_) => {
                            retire_task(pool, task_id, "broken_checks").await?;
                            Err(format!("task {task_id} was not graded per check"))
                        }
                    }
                }
            },
        };
        match scored {
            Err(why) => {
                record_infra_failure(pool, area, principle.id, task_id, condition, &why).await?;
                return Ok(Err(why));
            }
            Ok((audit, run_id, graded)) => {
                if pin.is_none() {
                    pin = audit.runner.clone().map(|runner| PairPin {
                        runner,
                        model: audit.model.clone(),
                        effort: audit.effort.clone(),
                    });
                }
                done.push((with, audit, run_id, graded));
            }
        }
    }
    if done[0].1.context_hash != done[1].1.context_hash {
        let why = "context_hash mismatch between the arms";
        record_infra_failure(pool, area, principle.id, task_id, "pair", why).await?;
        return Ok(Err(why.to_string()));
    }

    let mut tx = crate::storage::begin_write(pool).await?;
    let pair_seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(pair_seq), 0) + 1 FROM area_exam_results WHERE knowledge_id = ?",
    )
    .bind(principle.id)
    .fetch_one(&mut *tx)
    .await?;
    for (arm_pos, (with, audit, run_id, graded)) in (1_i64..).zip(done) {
        sqlx::query(
            "INSERT INTO area_exam_results
               (knowledge_id, task_id, round, condition, score, run_id, created_at,
                subject_agent_id, principle_knowledge_id, principle_hash, runner, model, effort,
                prompt_hash, protocol_version, pair_seq, pair_order, arm_pos, seed, context_hash,
                kind, checks_passed, checks_total)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(principle.id)
        .bind(task_id)
        .bind(pair_seq)
        .bind(if with { "with" } else { "without" })
        .bind(graded.score())
        .bind(run_id)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(audit.subject)
        // The principle under test for both arms; only the "without" arm's hash stays NULL.
        .bind(principle.id)
        .bind(audit.principle_hash)
        .bind(audit.runner)
        .bind(audit.model)
        .bind(audit.effort)
        .bind(audit.prompt_hash)
        .bind(EXAM_PROTOCOL_VERSION)
        .bind(pair_seq)
        .bind(order.as_str())
        .bind(arm_pos)
        .bind(seed as i64)
        .bind(audit.context_hash)
        .bind(kind.as_str())
        .bind(graded.passed)
        .bind(graded.total)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Ok(()))
}
