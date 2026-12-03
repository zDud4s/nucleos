//! The A/A check (design D5): both arms of a pair run without any principle, so a first-run
//! advantage can only come from the harness. Its pairs live in their own table and never count as
//! evidence about a principle.

use std::collections::BTreeMap;

use sqlx::SqlitePool;

use super::{
    AaVerdict, CodeExec, EXAM_PROTOCOL_VERSION, ExamRunner, PairOrder, PairPin, Scored, SetStatus,
    TaskDraw, TaskKind, aa_verdict, admitted_tasks, binomial_two_sided_p, draw_task, exam_prompt,
    exam_subject, new_pair_seed, pair_order, parse_checks, retire_task, reuse_cap, score_task,
    set_status,
};

/// The admitted tasks of every principle of the area whose current set is `ready`.
async fn probe_tasks(pool: &SqlitePool, area: &str) -> sqlx::Result<Vec<i64>> {
    let principles: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM knowledge WHERE scope_kind = 'area' AND scope_id = ? ORDER BY id",
    )
    .bind(area)
    .fetch_all(pool)
    .await?;
    let mut tasks = Vec::new();
    for id in principles {
        if set_status(pool, id).await? == Some(SetStatus::Ready) {
            tasks.extend(admitted_tasks(pool, id).await?);
        }
    }
    Ok(tasks)
}

/// Runs up to `pairs` A/A pairs of the area and returns how many were recorded. The batch stops at an
/// infrastructure failure (the pair is discarded) or when no task is left under the reuse cap.
pub async fn run_aa_pairs(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    pairs: usize,
) -> sqlx::Result<usize> {
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(0);
    };
    let mut done = 0;
    while done < pairs {
        let admitted = probe_tasks(pool, area).await?;
        let mut uses = Vec::with_capacity(admitted.len());
        for &task_id in &admitted {
            let kind: String = sqlx::query_scalar("SELECT kind FROM area_exam_tasks WHERE id = ?")
                .bind(task_id)
                .fetch_one(pool)
                .await?;
            if !exec.available() && TaskKind::parse(&kind) == Some(TaskKind::Coding) {
                continue;
            }
            let used: i64 = sqlx::query_scalar(
                "SELECT COUNT(DISTINCT pair_seq) FROM area_exam_aa_runs
                 WHERE area = ? AND task_id = ? AND protocol_version = ? AND invalidated_at IS NULL",
            )
            .bind(area)
            .bind(task_id)
            .bind(EXAM_PROTOCOL_VERSION)
            .fetch_one(pool)
            .await?;
            uses.push((task_id, used));
        }
        // The cap follows every admitted task, whether or not this platform can score it.
        let cap = reuse_cap(admitted.len());
        let TaskDraw::Task(task_id) = draw_task(&uses, cap, new_pair_seed()) else {
            break;
        };
        match one_aa_pair(pool, runner, exec, area, &subject, task_id).await? {
            Ok(()) => done += 1,
            Err(why) => {
                tracing::warn!(area, task_id, %why, "exam: A/A pair discarded");
                break;
            }
        }
    }
    Ok(done)
}

/// One A/A pair on one task. `Err` is an infrastructure failure: no row is written. It is not logged
/// with the principle pairs' failures, whose with/without asymmetry it would dilute.
async fn one_aa_pair(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    subject: &str,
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
    if checks.as_deref().and_then(parse_checks).is_none() {
        retire_task(pool, task_id, "broken_checks").await?;
        return Ok(Err(format!("task {task_id} has unusable checks")));
    }
    let prompt = exam_prompt(kind, &prompt);
    let seed = new_pair_seed();
    let order = pair_order(seed);
    // Arm A is `arm_pos` 1; the seed decides which of the two runs first.
    let arms: [i64; 2] = match order {
        PairOrder::WithFirst => [1, 2],
        PairOrder::WithoutFirst => [2, 1],
    };

    let mut pin: Option<PairPin> = None;
    let mut done = Vec::with_capacity(2);
    for arm_pos in arms {
        let output = match runner
            .run_pinned(subject, None, &prompt, pin.as_ref())
            .await
        {
            Ok(output) => output,
            Err(why) => return Ok(Err(why)),
        };
        let Some(audit) = output.audit else {
            return Ok(Err("the run left no launch audit".to_string()));
        };
        let (Some(engine), Some(model)) = (audit.runner.clone(), audit.model.clone()) else {
            return Ok(Err("the launch audit names no engine".to_string()));
        };
        if pin
            .as_ref()
            .is_some_and(|p| p.runner != engine || p.model != audit.model)
        {
            return Ok(Err(
                "the second arm drifted from the pinned engine".to_string()
            ));
        }
        let scored = score_task(kind, &key, &output.text, &prompt, checks.as_deref(), exec);
        let graded = match scored.await {
            Scored::Graded(graded) => graded,
            Scored::Infra(why) => return Ok(Err(why)),
            Scored::Score(_) => {
                retire_task(pool, task_id, "broken_checks").await?;
                return Ok(Err(format!("task {task_id} was not graded per check")));
            }
        };
        if pin.is_none() {
            pin = Some(PairPin {
                runner: engine.clone(),
                model: audit.model.clone(),
                effort: audit.effort.clone(),
            });
        }
        done.push((arm_pos, engine, model, audit, output.run_id, graded));
    }
    if done[0].3.context_hash != done[1].3.context_hash {
        return Ok(Err("context_hash mismatch between the arms".to_string()));
    }

    let mut tx = crate::storage::begin_write(pool).await?;
    let pair_seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(pair_seq), 0) + 1 FROM area_exam_aa_runs WHERE area = ?",
    )
    .bind(area)
    .fetch_one(&mut *tx)
    .await?;
    for (run_order, (arm_pos, engine, model, audit, run_id, graded)) in (1_i64..).zip(done) {
        sqlx::query(
            "INSERT INTO area_exam_aa_runs
               (area, pair_seq, arm_pos, run_order, seed, task_id, kind, score, checks_passed,
                checks_total, runner, model, prompt_hash, context_hash, run_id,
                protocol_version, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(area)
        .bind(pair_seq)
        .bind(arm_pos)
        .bind(run_order)
        .bind(seed as i64)
        .bind(task_id)
        .bind(kind.as_str())
        .bind(graded.score())
        .bind(graded.passed)
        .bind(graded.total)
        .bind(engine)
        .bind(model)
        .bind(audit.prompt_hash)
        .bind(audit.context_hash)
        .bind(run_id)
        .bind(EXAM_PROTOCOL_VERSION)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Ok(()))
}

/// The runner and model of the area's newest valid v3 run, principle pair or A/A.
pub async fn current_engine(
    pool: &SqlitePool,
    area: &str,
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as(concat!(
        "SELECT runner, model FROM (
             SELECT r.runner, r.model, r.created_at FROM area_exam_results r
             JOIN knowledge k ON k.id = r.knowledge_id
             WHERE k.scope_kind = 'area' AND k.scope_id = ? AND ",
        super::valid_result_sql!("r"),
        " UNION ALL
             SELECT runner, model, created_at FROM area_exam_aa_runs
             WHERE area = ? AND protocol_version = ? AND invalidated_at IS NULL
         ) WHERE runner IS NOT NULL AND model IS NOT NULL
         ORDER BY created_at DESC LIMIT 1"
    ))
    .bind(area)
    .bind(area)
    .bind(EXAM_PROTOCOL_VERSION)
    .fetch_optional(pool)
    .await
}

/// What the valid A/A pairs of one engine say.
#[derive(Default)]
struct AaTally {
    discordant: u64,
    first_wins: u64,
    ties: u64,
}

type AaRow = (i64, i64, f64, Option<i64>, Option<i64>);

async fn aa_tally(
    pool: &SqlitePool,
    area: &str,
    runner: &str,
    model: &str,
) -> sqlx::Result<AaTally> {
    let rows: Vec<AaRow> = sqlx::query_as(
        "SELECT pair_seq, run_order, score, checks_passed, checks_total FROM area_exam_aa_runs
         WHERE area = ? AND runner = ? AND model = ? AND protocol_version = ?
           AND invalidated_at IS NULL
         ORDER BY pair_seq, run_order",
    )
    .bind(area)
    .bind(runner)
    .bind(model)
    .bind(EXAM_PROTOCOL_VERSION)
    .fetch_all(pool)
    .await?;
    let mut pairs: BTreeMap<i64, Vec<AaRow>> = BTreeMap::new();
    for row in rows {
        pairs.entry(row.0).or_default().push(row);
    }
    let mut tally = AaTally::default();
    for arms in pairs.values() {
        let [first, second] = arms.as_slice() else {
            continue;
        };
        // Graded runs compare by their checks, exactly; the others by score.
        let ordering = match (first.3.zip(first.4), second.3.zip(second.4)) {
            (Some((p1, t1)), Some((p2, t2))) => (p1 * t2).cmp(&(p2 * t1)),
            _ => first.2.total_cmp(&second.2),
        };
        match ordering {
            std::cmp::Ordering::Equal => tally.ties += 1,
            other => {
                tally.discordant += 1;
                tally.first_wins += u64::from(other.is_gt());
            }
        }
    }
    Ok(tally)
}

/// The A/A verdict of one engine in the area, from its valid pairs.
pub async fn aa_status(
    pool: &SqlitePool,
    area: &str,
    runner: &str,
    model: &str,
) -> sqlx::Result<AaVerdict> {
    let tally = aa_tally(pool, area, runner, model).await?;
    Ok(aa_verdict(tally.first_wins, tally.discordant))
}

/// [`aa_status`] of the area's current engine; `Insufficient` when the area has none yet.
pub async fn aa_status_current(pool: &SqlitePool, area: &str) -> sqlx::Result<AaVerdict> {
    match current_engine(pool, area).await? {
        Some((runner, model)) => aa_status(pool, area, &runner, &model).await,
        None => Ok(AaVerdict::Insufficient),
    }
}

/// Logs the current engine's verdict when it differs from the last one logged for it; true when a
/// row was written. `Insufficient` is not a verdict and writes nothing.
pub async fn record_aa_check(pool: &SqlitePool, area: &str) -> sqlx::Result<bool> {
    let Some((runner, model)) = current_engine(pool, area).await? else {
        return Ok(false);
    };
    let tally = aa_tally(pool, area, &runner, &model).await?;
    let verdict = match aa_verdict(tally.first_wins, tally.discordant) {
        AaVerdict::Insufficient => return Ok(false),
        AaVerdict::Pass => "pass",
        AaVerdict::Fail => "fail",
    };
    let last: Option<String> = sqlx::query_scalar(
        "SELECT verdict FROM area_exam_aa_checks
         WHERE area = ? AND runner = ? AND model = ? AND protocol_version = ?
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(area)
    .bind(&runner)
    .bind(&model)
    .bind(EXAM_PROTOCOL_VERSION)
    .fetch_optional(pool)
    .await?;
    if last.as_deref() == Some(verdict) {
        return Ok(false);
    }
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO area_exam_aa_checks
           (area, protocol_version, runner, model, discordant, first_wins, ties, p_value, verdict,
            checked_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(area)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(runner)
    .bind(model)
    .bind(tally.discordant as i64)
    .bind(tally.first_wins as i64)
    .bind(tally.ties as i64)
    .bind(binomial_two_sided_p(
        tally.first_wins,
        tally.discordant,
        0.5,
    ))
    .bind(verdict)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(true)
}
