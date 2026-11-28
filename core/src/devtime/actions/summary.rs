//! The short per-project top-leaks summary (spec §6.3): the one the
//! `/projects/{id}/analytics/devtime/summary` route answers, an app chat appends to its system
//! prompt and the SessionStart hook hands the agent.

use serde::Serialize;
use sqlx::SqlitePool;

use crate::config::{DevtimeActionsConfig, DevtimeConfig, DevtimeRulesConfig};

/// Findings read to build the summary, heaviest first: what falls past the cap is the lightest tail.
const SUMMARY_SCAN: i64 = 200;
/// Rules in the short summary (spec §6.3 asks for a short one).
const SUMMARY_RULES: usize = 3;
/// The window of the summary: the last week.
const SUMMARY_DAYS: i64 = 7;

/// One rule's row of the per-project summary: how many cases, how sure the rule is, the lever and
/// one example to open. No minutes: `cost_ms` is a sort weight and is never summed (spec §6.7).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeakSummary {
    pub rule_id: String,
    pub lever: String,
    pub cases: i64,
    /// `None` below the rule's `min_cases` ("few cases"), never a number.
    pub precision: Option<f64>,
    pub example_session_id: String,
    pub example_finding_key: String,
}

/// `leaks` plus `text`, the few lines an agent reads (empty when there is nothing to say, so the
/// caller appends nothing).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DevtimeSummary {
    pub days: i64,
    pub leaks: Vec<LeakSummary>,
    pub text: String,
}

/// The rules with the most cases in the window, the heaviest finding of each as its example.
/// Findings the owner marked "not rework" are left out: telling an agent about them would repeat
/// the error the mark corrected.
pub async fn top_leaks(
    pool: &SqlitePool,
    rules: &DevtimeRulesConfig,
    project: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<DevtimeSummary> {
    use crate::devtime::store::FindingOrder;
    let window = crate::analytics::Window::new(SUMMARY_DAYS, now).expect("7 is an allowed window");
    let page = crate::analytics::devtime::devtime_findings(
        pool,
        rules,
        crate::config::ThresholdsSource::Default,
        crate::analytics::Scope::Project(project),
        window,
        now,
        &crate::analytics::devtime::FindingsQuery {
            rule_id: None,
            order: FindingOrder::Cost,
            limit: SUMMARY_SCAN,
            cursor: None,
        },
        None,
    )
    .await?;
    let mut by_rule: std::collections::BTreeMap<String, LeakSummary> = Default::default();
    for item in page.items.iter().filter(|item| {
        item.feedback
            .as_ref()
            .is_none_or(|mark| mark.verdict != "not_rework")
    }) {
        // Cost order: a rule's first finding is its heaviest and stays the example.
        by_rule
            .entry(item.rule_id.clone())
            .and_modify(|leak| leak.cases += item.count.max(1))
            .or_insert_with(|| LeakSummary {
                rule_id: item.rule_id.clone(),
                lever: item.lever.clone(),
                cases: item.count.max(1),
                precision: item.rule.as_ref().and_then(|rule| rule.precision),
                example_session_id: item.session_id.clone(),
                example_finding_key: item.finding_key.clone(),
            });
    }
    let mut leaks: Vec<LeakSummary> = by_rule.into_values().collect();
    leaks.sort_by(|a, b| {
        b.cases
            .cmp(&a.cases)
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    leaks.truncate(SUMMARY_RULES);
    let text = render_leaks(&leaks);
    Ok(DevtimeSummary {
        days: SUMMARY_DAYS,
        leaks,
        text,
    })
}

fn render_leaks(leaks: &[LeakSummary]) -> String {
    if leaks.is_empty() {
        return String::new();
    }
    let mut out = String::from("Recurring rework in this project's recent Claude Code sessions:\n");
    for leak in leaks {
        let precision = leak
            .precision
            .map_or_else(|| "few cases".to_string(), |p| format!("{:.0}%", p * 100.0));
        out.push_str(&format!(
            "- {} ({} cases, precision {precision}): lever {}; e.g. session {}\n",
            leak.rule_id, leak.cases, leak.lever, leak.example_session_id
        ));
    }
    out
}

/// The block an agent's prompt gets for `project`, or `None` when devtime actions are disabled,
/// there is nothing to say or the store cannot be read (a prompt never fails over this).
pub async fn prompt_block(
    pool: &SqlitePool,
    actions: &DevtimeActionsConfig,
    rules: &DevtimeRulesConfig,
    project: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    if !actions.enabled {
        return None;
    }
    match top_leaks(pool, rules, project, now).await {
        // Led by a blank line: it is concatenated after whatever the prompt already says.
        Ok(summary) => (!summary.text.is_empty()).then(|| format!("\n\n{}", summary.text)),
        Err(error) => {
            tracing::warn!(%error, "devtime: could not read the summary for a prompt");
            None
        }
    }
}

/// [`prompt_block`] for the project the conversation's directory belongs to, under the stored
/// `devtime` document. `None` for a chat with no directory or one on no roster row.
pub async fn for_chat(pool: &SqlitePool, cwd: Option<&std::path::Path>) -> Option<String> {
    let cwd = cwd?;
    let actions = crate::devtime::current_actions(&DevtimeActionsConfig::default());
    if !actions.enabled {
        return None;
    }
    // Shells out to git, so only once the feature is known to be on.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let project = crate::execution::vcs::project_for_worktree(pool, cwd, deadline)
        .await
        .ok()?;
    let rules = crate::settings::get_opt::<DevtimeConfig>(&crate::settings::Scope::Machine)
        .map_or_else(DevtimeRulesConfig::default, |doc| doc.rules.clone());
    prompt_block(pool, &actions, &rules, &project, chrono::Utc::now()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // Inline rather than `devtime::store::fixture`: only the columns the summary reads vary.
    async fn finding(pool: &SqlitePool, key: &str, project: &str, at: &str, cost_ms: i64) {
        sqlx::query(
            "INSERT INTO devtime_findings (finding_key, project_id, session_id, scope, rule_id,
                 rule_version, level, waste, lever, confidence, lane, started_at, ended_at,
                 cost_ms, count, rules_version, parser_version)
             VALUES (?, ?, 's1', 'session', 'A1', 1, 'base', 'rework', 'spec_gap', 'inferred',
                     'main', ?, ?, ?, 1, 'v1', 1)",
        )
        .bind(key)
        .bind(project)
        .bind(at)
        .bind(at)
        .bind(cost_ms)
        .execute(pool)
        .await
        .unwrap();
    }

    fn at_noon() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-10-17T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    const AT: &str = "2026-10-15T09:00:00.000Z";

    #[tokio::test]
    async fn top_leaks_group_by_rule_skip_not_rework_and_stay_in_the_project() {
        let pool = crate::testdb::fresh_pool().await;
        finding(&pool, "k1", "alpha", AT, 10).await;
        finding(&pool, "k2", "alpha", AT, 30).await;
        finding(&pool, "k3", "alpha", AT, 5).await;
        finding(&pool, "k4", "beta", AT, 99).await;
        crate::devtime::precision::mark_case(&pool, "k3", "not_rework", None)
            .await
            .unwrap();

        let summary = top_leaks(&pool, &Default::default(), "alpha", at_noon())
            .await
            .unwrap();

        assert_eq!(summary.leaks.len(), 1);
        assert_eq!(
            summary.leaks[0].cases, 2,
            "k3 is marked, k4 is another project"
        );
        assert_eq!(summary.leaks[0].example_finding_key, "k2", "the heaviest");
        assert!(summary.text.contains("A1") && summary.text.contains("2 cases"));
        let none = top_leaks(&pool, &Default::default(), "gamma", at_noon())
            .await
            .unwrap();
        assert_eq!(none.text, "", "nothing to say, nothing to append");
    }

    #[tokio::test]
    async fn a_prompt_gets_nothing_when_disabled_or_empty() {
        let pool = crate::testdb::fresh_pool().await;
        finding(&pool, "k1", "alpha", AT, 10).await;
        let on = DevtimeActionsConfig {
            enabled: true,
            ..Default::default()
        };
        let off = DevtimeActionsConfig {
            enabled: false,
            ..Default::default()
        };
        let rules = DevtimeRulesConfig::default();

        let block = prompt_block(&pool, &on, &rules, "alpha", at_noon()).await;
        assert!(block.is_some_and(|b| b.starts_with("\n\n") && b.contains("A1")));
        assert_eq!(
            prompt_block(&pool, &off, &rules, "alpha", at_noon()).await,
            None
        );
        assert_eq!(
            prompt_block(&pool, &on, &rules, "gamma", at_noon()).await,
            None
        );
    }
}
