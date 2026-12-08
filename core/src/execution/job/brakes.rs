//! What stops a job that is still allowed to run: budget, lifetime and the other brakes.

use super::*;

/// Whether the brakes let this job start another node right now.
pub(super) enum Brake {
    Go,
    /// Comes back on its own; park and try again.
    Park {
        reason: &'static str,
        detail: String,
    },
    /// Will not come back inside this job's life; stop and hand back what is on the branch.
    Stop {
        detail: String,
    },
}

/// Whether starting one more node would take this job past its own allowance, and how to say so.
///
/// Asks about the NEXT node, never the one in flight: killing a node mid-flight would waste what it
/// already spent and leave the tree in a state no gate has measured.
pub(super) async fn job_over_budget(
    pool: &SqlitePool,
    job: &JobRow,
    limit: f64,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<String>> {
    let spent = crate::governance::budget::job_spend(pool, job.id, now).await?;
    let reserve = crate::governance::budget::load_budget_config(pool)
        .await?
        .per_run_reserve_usd;
    if spent + reserve <= limit {
        return Ok(None);
    }
    Ok(Some(format!(
        "this job has spent ${spent:.2} of its ${limit:.2} allowance, and the next node reserves \
         ${reserve:.2}"
    )))
}

pub(super) async fn brakes(state: &AppState, job: &JobRow, now: DateTime<Utc>) -> Brake {
    // Re-read per node rather than once per pass. A pass can spend a whole gate timeout inside one
    // job, and a stop that keeps starting work for another fifteen minutes is not a stop. Fails
    // closed: a switch that cannot be read holds the job rather than releasing it.
    match crate::governance::autopilot::kill_switch_engaged(&state.pool).await {
        Ok(false) => {}
        _ => {
            return Brake::Park {
                reason: "kill-switch",
                detail: "the emergency stop is engaged".to_owned(),
            };
        }
    }

    // The house budget paces PROACTIVE autonomy; a job commissioned with its own `budget_usd` is bounded
    // by that instead. A requested job with no allowance keeps the house limits, so it is never unbounded.
    if !job.commissioned_with_an_allowance() {
        // Which of the two limits fired decides whether waiting is patience or a hang.
        match crate::governance::budget::budget_permits_new_run(&state.pool, now).await {
            crate::governance::budget::BudgetDecision::Allow => {}
            crate::governance::budget::BudgetDecision::Pause {
                reason,
                kind: crate::governance::budget::PauseKind::Transient,
                source,
            } => {
                return Brake::Park {
                    reason: source,
                    detail: reason,
                };
            }
            crate::governance::budget::BudgetDecision::Pause {
                reason,
                kind: crate::governance::budget::PauseKind::Window,
                ..
            } => return Brake::Stop { detail: reason },
        }
    }

    match crate::quota::quota_permits_new_run(
        &state.pool,
        Some(&state.quota),
        &state.quota.provider,
        now,
    )
    .await
    {
        crate::quota::QuotaDecision::Allow => {}
        crate::quota::QuotaDecision::Pause { reason, resets_at }
            if resets_at.is_some_and(|reset| {
                DateTime::parse_from_rfc3339(&job.created_at)
                    .map(|created| reset < created.with_timezone(&Utc) + lifetime_ceiling(job))
                    .unwrap_or(false)
            }) =>
        {
            return Brake::Park {
                reason: crate::quota::PAUSE_SOURCE,
                detail: reason,
            };
        }
        crate::quota::QuotaDecision::Pause { reason, .. } => return Brake::Stop { detail: reason },
    }

    // Every account of the engine is at its usage limit: wait for the earliest reset instead of
    // launching a node that dies on the same wall. One account with room is not a brake, the pool
    // hands it to the node.
    if let Some(brake) = account_limit_brake(job, now) {
        return brake;
    }

    // The job's own ceiling — under the house's for work nobody asked for, and INSTEAD of it for
    // work somebody did. Two different questions and both worth asking: a job can be stopped by
    // what it was given or by what is left in the till.
    // `Stop`, not `Park`: a calendar window reopens, a task's allowance does not.
    if let Some(limit) = job.budget_usd {
        match job_over_budget(&state.pool, job, limit, now).await {
            // Fails CLOSED, like every other brake here: a spend that cannot be read stops the job
            // rather than letting it keep spending against a number nobody could check.
            Err(error) => {
                return Brake::Stop {
                    detail: format!("this job's spend could not be read: {error}"),
                };
            }
            Ok(Some(detail)) => return Brake::Stop { detail },
            Ok(None) => {}
        }
    }

    // Somebody asked that this job and another not run at the same time, and the other one is
    // running. `Park` and never `Stop`: the reason lifts by itself the moment the partner ends, and
    // stopping would throw away a job for a wait measured in minutes. Fails CLOSED like the other brakes.
    match crate::governance::exclusion::blocking_partner(&state.pool, job.id).await {
        Ok(None) => {}
        Ok(Some(partner)) => {
            return Brake::Park {
                reason: "excluded",
                detail: format!("job {partner} is running and the two are excluded"),
            };
        }
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not read this job's exclusions");
            return Brake::Park {
                reason: "excluded",
                detail: format!("this job's exclusions could not be read: {error}"),
            };
        }
    }

    // The attention brake is checked on every pass, not only at admission, so a job admitted earlier stops
    // starting nodes once the owner is at the keyboard. The item in flight is never killed. It is read
    // here, per project in `autopilot.yaml`; an unreadable rules file leaves the brake ON.
    let brake_applies = match crate::project::rules::autopilot(&job.project_id) {
        Ok(rules) => rules.attention_brake(),
        Err(error) => {
            tracing::warn!(
                job_id = job.id,
                %error,
                "could not read this project's autopilot rules; keeping the attention brake on"
            );
            true
        }
    };
    if !brake_applies {
        return Brake::Go;
    }

    match crate::attention::attention_permits_new_run(
        &state.pool,
        &state.run_handles,
        &job.project_id,
        now,
    )
    .await
    {
        crate::attention::AttentionDecision::Allow => Brake::Go,
        crate::attention::AttentionDecision::Defer { reason, .. } => Brake::Park {
            reason: "attention",
            detail: reason,
        },
    }
}

pub(super) fn lifetime_ceiling(job: &JobRow) -> chrono::Duration {
    if job.commissioned_with_an_allowance() {
        COMMISSIONED_JOB_LIFETIME
    } else {
        MAX_JOB_LIFETIME
    }
}
