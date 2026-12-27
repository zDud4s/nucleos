//! `NUCLEOS_GATE_TIER` for verify units: `fast` for a dev gate of a project whose post-merge gate
//! runs the slow tier, `all` otherwise and always for the post-merge gate, its recheck and its
//! bisection. A `fast` unit's fingerprint is marked, so its green never answers an `all` request.

use sqlx::SqlitePool;

use super::caller::Caller;
use super::runs;
use crate::config::AutopilotRules;

/// Read by `scripts/gates.sh`. Set on every unit, so an inherited value cannot leak.
pub const GATE_TIER_ENV: &str = "NUCLEOS_GATE_TIER";

/// Leads the fingerprint of a `fast` unit, so the cache, the prior-run skip and the join of units
/// in flight all keep the tiers apart.
const FAST_MARK: &str = "fast:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Fast,
    All,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Fast => "fast",
            Tier::All => "all",
        }
    }
}

/// `Fast` only when a post-merge gate will run the slow tier.
pub fn of_rules(rules: &AutopilotRules) -> Tier {
    if rules.gate_after_land && rules.postgate_command().is_some() {
        Tier::Fast
    } else {
        Tier::All
    }
}

/// The tier a project's dev gates run at now; unreadable rules read as `All`.
pub fn of_project(project_id: &str) -> Tier {
    crate::project::rules::autopilot(project_id).map_or(Tier::All, |rules| of_rules(&rules))
}

pub fn for_caller(caller: Caller, rules: &AutopilotRules) -> Tier {
    if caller.is_postgate_family() {
        Tier::All
    } else {
        of_rules(rules)
    }
}

/// The fingerprint a unit of `tier` is stored, cached and joined under.
pub fn keyed(tier: Tier, fingerprint: String) -> String {
    match tier {
        Tier::Fast => format!("{FAST_MARK}{fingerprint}"),
        Tier::All => fingerprint,
    }
}

/// Whether `keyed` (either tier) was built from `content_fingerprint`.
pub fn same_content(keyed: &str, content_fingerprint: &str) -> bool {
    keyed.strip_prefix(FAST_MARK).unwrap_or(keyed) == content_fingerprint
}

/// The tier of a queued unit. It follows the mark the unit was keyed with, never the rules as they
/// read now, except for a probe: it has no fingerprint and nothing reuses it.
fn unit_tier(requested_by: &str, fingerprint: Option<&str>, rules_tier: impl Fn() -> Tier) -> Tier {
    if requested_by == runs::REQUESTED_BY_PROBE {
        rules_tier()
    } else if fingerprint.is_some_and(|f| f.starts_with(FAST_MARK)) {
        Tier::Fast
    } else {
        Tier::All
    }
}

/// `requested_by`, `fingerprint`, `project_id` of a `verify_runs` row.
type UnitRow = (String, Option<String>, Option<String>);

/// The variable for `unit_id`; `all` on any doubt.
pub async fn env(pool: &SqlitePool, unit_id: i64) -> Vec<(String, String)> {
    let row: Result<Option<UnitRow>, sqlx::Error> = sqlx::query_as(
        "SELECT requested_by, fingerprint, project_id FROM verify_runs WHERE id = ?",
    )
    .bind(unit_id)
    .fetch_optional(pool)
    .await;
    let tier = match row {
        Ok(Some((requested_by, fingerprint, project))) => {
            unit_tier(&requested_by, fingerprint.as_deref(), || {
                project.as_deref().map_or(Tier::All, of_project)
            })
        }
        Ok(None) => Tier::All,
        Err(error) => {
            tracing::warn!(%error, unit_id, "verify: cannot tell a unit's gate tier");
            Tier::All
        }
    };
    vec![(GATE_TIER_ENV.to_owned(), tier.as_str().to_owned())]
}

/// Whether the units `run_ids` are proof enough for a request of tier `needed`. An `All` need
/// refuses any `fast` unit and any probe; a failed read refuses too.
pub async fn satisfies(pool: &SqlitePool, run_ids: &[i64], needed: Tier) -> sqlx::Result<bool> {
    if needed == Tier::Fast {
        return Ok(true);
    }
    for id in run_ids {
        let full: Option<bool> = sqlx::query_scalar(
            "SELECT requested_by <> ? AND COALESCE(fingerprint, '') NOT LIKE ?
             FROM verify_runs WHERE id = ?",
        )
        .bind(runs::REQUESTED_BY_PROBE)
        .bind(format!("{FAST_MARK}%"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
        if full != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::store::{CacheKey, cache_lookup, cache_store, prior_run};

    fn rules(gate_after_land: bool, gate_command: Option<&str>) -> AutopilotRules {
        AutopilotRules {
            gate_after_land,
            gate_command: gate_command.map(str::to_owned),
            ..AutopilotRules::default()
        }
    }

    async fn unit_of(pool: &SqlitePool, requested_by: &str, fingerprint: &str) -> i64 {
        runs::enqueue(
            pool,
            &runs::Request {
                project_id: Some("p".to_owned()),
                worktree: "/w".to_owned(),
                scope: "scope".to_owned(),
                origin: runs::ORIGIN_VERIFY.to_owned(),
                origin_id: None,
                requested_by: requested_by.to_owned(),
                group_name: Some("core".to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["run-tests".to_owned()],
                fingerprint: Some(fingerprint.to_owned()),
                priority: runs::PRIORITY_INTERACTIVE,
                weight: 1,
                timeout_ms: 0,
            },
            0,
        )
        .await
        .unwrap()
        .id
    }

    #[test]
    fn a_dev_gate_is_fast_only_with_a_postgate_behind_it() {
        let with = rules(true, Some("gates"));
        assert_eq!(for_caller(Caller::Owner, &with), Tier::Fast);
        assert_eq!(for_caller(Caller::Run(1), &with), Tier::Fast);
        assert_eq!(for_caller(Caller::Job(1), &with), Tier::Fast);
        for without in [rules(false, Some("gates")), rules(true, None)] {
            assert_eq!(for_caller(Caller::Owner, &without), Tier::All);
        }
        for caller in [Caller::Postgate, Caller::FlakeCheck, Caller::Bisect] {
            assert_eq!(for_caller(caller, &with), Tier::All);
        }
    }

    #[tokio::test]
    async fn the_env_follows_the_units_mark() {
        let pool = crate::testdb::fresh_pool().await;
        let fast = unit_of(&pool, "scope", &keyed(Tier::Fast, "fp".to_owned())).await;
        let all = unit_of(&pool, runs::REQUESTED_BY_POSTGATE, "fp").await;
        for (id, value) in [(fast, "fast"), (all, "all"), (all + 100, "all")] {
            assert_eq!(
                env(&pool, id).await,
                vec![(GATE_TIER_ENV.to_owned(), value.to_owned())]
            );
        }
    }

    fn key<'a>(argv: &'a [String], fingerprint: &'a str) -> CacheKey<'a> {
        CacheKey {
            project_id: "p",
            group: "core",
            kind: "test",
            argv,
            fingerprint,
        }
    }

    #[tokio::test]
    async fn a_fast_green_never_answers_an_all_request() {
        let pool = crate::testdb::fresh_pool().await;
        let marked = keyed(Tier::Fast, "fp".to_owned());
        assert!(same_content(&marked, "fp") && !same_content(&marked, "other"));

        let fast = unit_of(&pool, "scope", &marked).await;
        // Not joined while in flight.
        assert_ne!(unit_of(&pool, "scope", "fp").await, fast);

        // Not served from the cache, nor skipped as already ended in this worktree.
        sqlx::query("UPDATE verify_runs SET status = 'passed' WHERE id = ?")
            .bind(fast)
            .execute(&pool)
            .await
            .unwrap();
        let argv = vec!["run-tests".to_owned()];
        cache_store(&pool, &key(&argv, &marked), fast, None, 0)
            .await
            .unwrap();
        assert!(
            cache_lookup(&pool, &key(&argv, "fp"), 1, 7)
                .await
                .unwrap()
                .is_none()
        );
        let prior = prior_run(&pool, "/w", Some("core"), "test", &argv, "fp")
            .await
            .unwrap();
        assert!(prior.is_none());

        // Not proof of a tree for a full need.
        assert!(!satisfies(&pool, &[fast], Tier::All).await.unwrap());
        assert!(satisfies(&pool, &[fast], Tier::Fast).await.unwrap());
    }
}
