//! Per week / project / aggregate metrics, each with its case
//! count and confidence, and first-pass success by model × subagent type × effort.
//!
//! * avoidable fraction = (rework + avoidable inefficiency) / active time;
//! * flow efficiency    = useful / active time;
//! * first-pass success = attempts whose gate/test verdict is `passed` over those whose verdict was
//!   measured. The verdict is `devtime_attempt_marks.verified`, never the agent's own claim; an
//!   attempt that was `not_measured` (or has no mark) is counted apart and stays out of the ratio.
//!
//! Descriptive only: rows are sorted by name, never ranked, and every row carries its `n`.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::Serialize;
use sqlx::SqlitePool;

use crate::analytics::Window;
use crate::analytics::devtime::{ratio, window_stamps};

/// The body of `GET /analytics/devtime/metrics`.
#[derive(Debug, Serialize)]
pub struct MetricsReport {
    pub time: TimeReport,
    pub first_pass: Vec<FirstPassRow>,
}

/// [`time_report`] and [`first_pass`] over one window.
pub async fn window_report(
    pool: &SqlitePool,
    project: Option<&str>,
    window: Window,
    now: DateTime<Utc>,
) -> sqlx::Result<MetricsReport> {
    let (since, until) = window_stamps(window, now);
    Ok(MetricsReport {
        time: time_report(pool, project, &since, &until).await?,
        first_pass: first_pass(pool, project, &since, &until).await?,
    })
}

const ACTIVE: [&str; 5] = [
    "model",
    "tool",
    "subagent",
    "wait_background",
    "wait_machine",
];

/// One span, as the metrics need it.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSpan {
    pub project_id: String,
    pub started_at: DateTime<Utc>,
    pub ms: i64,
    pub kind: String,
    pub waste: Option<String>,
    pub confidence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TimeMetrics {
    pub active_ms: i64,
    pub useful_ms: i64,
    pub rework_ms: i64,
    pub avoidable_ms: i64,
    /// Number of spans behind the figures.
    pub cases: i64,
    /// Share of the active time that is `inferred`, not `exact`.
    pub inferred_share: Option<f64>,
    /// `exact` when no inferred span contributes, otherwise `inferred`.
    pub confidence: &'static str,
    pub avoidable_fraction: Option<f64>,
    pub flow_efficiency: Option<f64>,
}

#[derive(Default)]
struct Acc {
    m: TimeMetrics,
    inferred_ms: i64,
}

impl Acc {
    fn add(&mut self, span: &MetricSpan) {
        self.m.active_ms += span.ms;
        self.m.cases += 1;
        match span.waste.as_deref() {
            Some("rework") => self.m.rework_ms += span.ms,
            Some("avoidable") => self.m.avoidable_ms += span.ms,
            _ => self.m.useful_ms += span.ms,
        }
        if span.confidence == "inferred" {
            self.inferred_ms += span.ms;
        }
    }

    fn finish(mut self) -> TimeMetrics {
        let m = &mut self.m;
        m.inferred_share = ratio(self.inferred_ms, m.active_ms);
        m.avoidable_fraction = ratio(m.rework_ms + m.avoidable_ms, m.active_ms);
        m.flow_efficiency = ratio(m.useful_ms, m.active_ms);
        m.confidence = if self.inferred_ms > 0 {
            "inferred"
        } else {
            "exact"
        };
        self.m
    }
}

/// The Monday (UTC) of the span's week, as `YYYY-MM-DD`.
pub fn week_of(at: DateTime<Utc>) -> String {
    let day: NaiveDate = at.date_naive();
    let monday = day - Duration::days(i64::from(day.weekday().num_days_from_monday()));
    monday.format("%Y-%m-%d").to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WeekRow {
    pub week: String,
    #[serde(flatten)]
    pub metrics: TimeMetrics,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectRow {
    pub project_id: String,
    #[serde(flatten)]
    pub metrics: TimeMetrics,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimeReport {
    pub aggregate: TimeMetrics,
    /// Oldest week first.
    pub weeks: Vec<WeekRow>,
    /// Sorted by project id; never ranked.
    pub projects: Vec<ProjectRow>,
}

/// Folds the spans. Pure.
pub fn fold_time(spans: &[MetricSpan]) -> TimeReport {
    let mut all = Acc::default();
    let mut weeks: BTreeMap<String, Acc> = BTreeMap::new();
    let mut projects: BTreeMap<String, Acc> = BTreeMap::new();
    for span in spans
        .iter()
        .filter(|s| ACTIVE.contains(&s.kind.as_str()) && s.ms > 0)
    {
        all.add(span);
        weeks.entry(week_of(span.started_at)).or_default().add(span);
        projects
            .entry(span.project_id.clone())
            .or_default()
            .add(span);
    }
    TimeReport {
        aggregate: all.finish(),
        weeks: weeks
            .into_iter()
            .map(|(week, acc)| WeekRow {
                week,
                metrics: acc.finish(),
            })
            .collect(),
        projects: projects
            .into_iter()
            .map(|(project_id, acc)| ProjectRow {
                project_id,
                metrics: acc.finish(),
            })
            .collect(),
    }
}

/// Spans started in `[since, until)`, optionally of one project.
pub async fn time_report(
    pool: &SqlitePool,
    project: Option<&str>,
    since: &str,
    until: &str,
) -> sqlx::Result<TimeReport> {
    let rows: Vec<(String, String, i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT ss.project_id, sp.started_at,
                CAST(ROUND((julianday(sp.ended_at) - julianday(sp.started_at)) * 86400000.0) AS INTEGER),
                sp.kind, sp.waste, sp.confidence
         FROM devtime_spans sp
         JOIN devtime_sessions ss ON ss.session_id = sp.session_id
         WHERE sp.started_at >= ?1 AND sp.started_at < ?2 AND (?3 IS NULL OR ss.project_id = ?3)
         ORDER BY sp.started_at, sp.id",
    )
    .bind(since)
    .bind(until)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let spans: Vec<MetricSpan> = rows
        .into_iter()
        .filter_map(|(project_id, at, ms, kind, waste, confidence)| {
            let started_at = DateTime::parse_from_rfc3339(&at).ok()?.with_timezone(&Utc);
            Some(MetricSpan {
                project_id,
                started_at,
                ms,
                kind,
                waste,
                confidence,
            })
        })
        .collect();
    Ok(fold_time(&spans))
}

/* ----------------------------------------------------- first-pass success -- */

#[derive(Debug, Clone, PartialEq)]
pub struct PassFact {
    pub model: Option<String>,
    pub agent_type: Option<String>,
    pub effort: Option<String>,
    pub verified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FirstPassRow {
    pub model: String,
    pub agent_type: String,
    pub effort: String,
    /// Attempts in the cell (the `n` the screen must show).
    pub n: i64,
    pub passed: i64,
    pub failed: i64,
    /// No verdict: `not_measured` or no mark yet. Left out of the ratio.
    pub not_measured: i64,
    /// `passed / (passed + failed)`; `None` when nothing was measured.
    pub first_pass: Option<f64>,
}

pub const UNKNOWN: &str = "unknown";

/// Groups by model × subagent type × effort. Sorted by those names, never by the rate.
pub fn fold_first_pass(facts: &[PassFact]) -> Vec<FirstPassRow> {
    let mut cells: BTreeMap<(String, String, String), FirstPassRow> = BTreeMap::new();
    for fact in facts {
        let key = (
            fact.model.clone().unwrap_or_else(|| UNKNOWN.into()),
            fact.agent_type.clone().unwrap_or_else(|| UNKNOWN.into()),
            fact.effort.clone().unwrap_or_else(|| UNKNOWN.into()),
        );
        let row = cells.entry(key.clone()).or_insert_with(|| FirstPassRow {
            model: key.0.clone(),
            agent_type: key.1.clone(),
            effort: key.2.clone(),
            n: 0,
            passed: 0,
            failed: 0,
            not_measured: 0,
            first_pass: None,
        });
        row.n += 1;
        match fact.verified.as_deref() {
            Some("passed") => row.passed += 1,
            Some("failed") => row.failed += 1,
            _ => row.not_measured += 1,
        }
    }
    cells
        .into_values()
        .map(|mut row| {
            row.first_pass = ratio(row.passed, row.passed + row.failed);
            row
        })
        .collect()
}

/// One query row: model, agent type, effort, gate verdict.
type PassRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Agent attempts started in `[since, until)`, with the gate verdict of their mark.
pub async fn first_pass(
    pool: &SqlitePool,
    project: Option<&str>,
    since: &str,
    until: &str,
) -> sqlx::Result<Vec<FirstPassRow>> {
    let rows: Vec<PassRow> = sqlx::query_as(
        "SELECT a.model, a.agent_type, a.effort, m.verified
             FROM devtime_attempts a
             JOIN devtime_sessions ss ON ss.session_id = a.session_id
             LEFT JOIN devtime_attempt_marks m ON m.attempt_id = a.attempt_id
             WHERE a.started_at >= ?1 AND a.started_at < ?2 AND a.kind = 'agent'
               AND (?3 IS NULL OR ss.project_id = ?3)",
    )
    .bind(since)
    .bind(until)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let facts: Vec<PassFact> = rows
        .into_iter()
        .map(|(model, agent_type, effort, verified)| PassFact {
            model,
            agent_type,
            effort,
            verified,
        })
        .collect();
    Ok(fold_first_pass(&facts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn span(project: &str, when: &str, ms: i64, waste: Option<&str>, conf: &str) -> MetricSpan {
        MetricSpan {
            project_id: project.into(),
            started_at: at(when),
            ms,
            kind: "model".into(),
            waste: waste.map(str::to_string),
            confidence: conf.into(),
        }
    }

    #[test]
    fn weeks_start_on_monday() {
        assert_eq!(week_of(at("2026-11-23T10:00:00Z")), "2026-11-23");
        assert_eq!(week_of(at("2026-11-29T23:59:59Z")), "2026-11-23");
        assert_eq!(week_of(at("2026-11-30T00:00:00Z")), "2026-11-30");
    }

    #[test]
    fn fold_time_reports_the_fractions_with_cases_and_confidence() {
        let spans = [
            span("a", "2026-11-23T10:00:00Z", 6_000, None, "exact"),
            span("a", "2026-11-24T10:00:00Z", 2_000, Some("rework"), "exact"),
            span(
                "b",
                "2026-11-30T10:00:00Z",
                1_000,
                Some("avoidable"),
                "inferred",
            ),
            span("b", "2026-11-30T11:00:00Z", 1_000, None, "exact"),
        ];
        let report = fold_time(&spans);
        assert_eq!(report.aggregate.cases, 4);
        assert_eq!(report.aggregate.avoidable_fraction, Some(0.3));
        assert_eq!(report.aggregate.flow_efficiency, Some(0.7));
        assert_eq!(report.aggregate.confidence, "inferred");
        let weeks: Vec<&str> = report.weeks.iter().map(|w| w.week.as_str()).collect();
        assert_eq!(weeks, vec!["2026-11-23", "2026-11-30"]);
        assert_eq!(report.weeks[0].metrics.confidence, "exact");
        assert_eq!(report.weeks[0].metrics.avoidable_fraction, Some(0.25));
        assert_eq!(report.weeks[1].metrics.inferred_share, Some(0.5));
        assert_eq!(report.projects.len(), 2);
        assert_eq!(report.projects[0].project_id, "a");
        assert_eq!(report.projects[0].metrics.cases, 2);
    }

    #[test]
    fn idle_spans_and_an_empty_window_have_no_ratio() {
        let mut idle = span("a", "2026-11-23T10:00:00Z", 5_000, None, "exact");
        idle.kind = "idle".into();
        let report = fold_time(&[idle]);
        assert_eq!(report.aggregate.cases, 0);
        assert_eq!(report.aggregate.avoidable_fraction, None);
        assert_eq!(report.aggregate.flow_efficiency, None);
        assert!(report.weeks.is_empty());
    }

    fn fact(model: &str, kind: &str, effort: Option<&str>, verified: Option<&str>) -> PassFact {
        PassFact {
            model: Some(model.into()),
            agent_type: Some(kind.into()),
            effort: effort.map(str::to_string),
            verified: verified.map(str::to_string),
        }
    }

    #[test]
    fn first_pass_uses_the_gate_verdict_and_keeps_unmeasured_apart() {
        let rows = fold_first_pass(&[
            fact("opus", "reviewer", Some("high"), Some("passed")),
            fact("opus", "reviewer", Some("high"), Some("failed")),
            fact("opus", "reviewer", Some("high"), Some("not_measured")),
            fact("opus", "reviewer", Some("high"), None),
            fact("haiku", "reviewer", None, Some("failed")),
        ]);
        assert_eq!(rows.len(), 2);
        // Sorted by name: haiku before opus, never by rate.
        assert_eq!(rows[0].model, "haiku");
        assert_eq!(rows[0].effort, "unknown");
        assert_eq!(rows[0].first_pass, Some(0.0));
        assert_eq!(rows[1].n, 4);
        assert_eq!(rows[1].not_measured, 2);
        assert_eq!(rows[1].first_pass, Some(0.5));
    }

    #[test]
    fn a_cell_with_nothing_measured_has_no_rate() {
        let rows = fold_first_pass(&[fact("opus", "x", None, Some("not_measured"))]);
        assert_eq!(rows[0].first_pass, None);
        assert_eq!(rows[0].n, 1);
    }

    #[tokio::test]
    async fn the_reads_filter_by_window_and_project() {
        let pool = crate::testdb::fresh_pool().await;
        for (id, project) in [("s1", "p1"), ("s2", "p2")] {
            sqlx::query(
                "INSERT INTO devtime_sessions (session_id, project_id, parser_version, updated_at)
                 VALUES (?, ?, 1, '2026-11-23T00:00:00.000Z')",
            )
            .bind(id)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO devtime_spans (session_id, lane, kind, started_at, ended_at, waste, confidence, parser_version)
                 VALUES (?, 'main', 'model', '2026-11-24T10:00:00.000Z', '2026-11-24T10:00:10.000Z', 'rework', 'exact', 1)",
            )
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO devtime_attempts (attempt_id, session_id, lane, tool_use_id, kind, tool_name, agent_type, model, effort, started_at, outcome, parser_version)
                 VALUES (?, ?, 'main', ?, 'agent', 'Task', 'reviewer', 'opus', 'high', '2026-11-24T10:00:00.000Z', 'ok', 1)",
            )
            .bind(format!("a-{id}"))
            .bind(id)
            .bind(format!("t-{id}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO devtime_attempt_marks (attempt_id, session_id, verified, rules_version)
             VALUES ('a-s1', 's1', 'passed', 'v1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (since, until) = ("2026-11-23T00:00:00.000Z", "2026-11-30T00:00:00.000Z");
        let all = time_report(&pool, None, since, until).await.unwrap();
        assert_eq!(all.projects.len(), 2);
        assert_eq!(all.aggregate.active_ms, 20_000);
        let one = time_report(&pool, Some("p1"), since, until).await.unwrap();
        assert_eq!(one.aggregate.cases, 1);
        assert_eq!(one.aggregate.avoidable_fraction, Some(1.0));
        let outside = time_report(&pool, None, until, "2026-12-07T00:00:00.000Z")
            .await
            .unwrap();
        assert_eq!(outside.aggregate.cases, 0);

        let rows = first_pass(&pool, None, since, until).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].n, rows[0].passed, rows[0].not_measured), (2, 1, 1));
        assert_eq!(rows[0].first_pass, Some(1.0));
        assert_eq!(
            first_pass(&pool, Some("p2"), since, until).await.unwrap()[0].first_pass,
            None
        );
    }
}
