//! The recorded quota history as one series per provider window (spec §6, `GET /analytics/quota`).
//! Rows are written by `quota::record` (migration 0199); this module only reads them. On a central
//! it reads `unified_quota_history` (0326): its own points and every node's, each machine its own
//! series, because two machines' windows are two different quotas.

use serde::Serialize;
use sqlx::SqlitePool;

use super::Window;

/// `GET /analytics/quota` (spec §6). Global only.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaAnalytics {
    pub days: i64,
    pub timezone: &'static str,
    /// The oldest recorded point, window or not: where the history begins. `None` when empty.
    pub since: Option<String>,
    pub series: Vec<QuotaSeries>,
}

/// One provider window, its points by `at` ascending. Steps, not a line: each point holds until
/// the next.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaSeries {
    /// The machine whose points these are.
    pub machine_id: String,
    pub provider: String,
    /// `5h` or `7d`.
    pub window: String,
    /// The latest point's fidelity (`official` or `derived`).
    pub fidelity: String,
    pub points: Vec<QuotaPoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotaPoint {
    pub at: String,
    /// In [0,1], as stored; the page shows a percentage.
    pub used_fraction: f64,
    pub resets_at: Option<String>,
    pub stale: bool,
}

#[derive(sqlx::FromRow)]
struct HistoryRow {
    machine_id: String,
    provider: String,
    window_name: String,
    used_fraction: f64,
    resets_at: Option<String>,
    fidelity: String,
    stale: i64,
    recorded_at: String,
}

/// The recorded quota history inside `window` (0199, written by `quota::record`), of every machine
/// or of the one `machine` names (an unknown id answers no series).
pub async fn quota_history(
    pool: &SqlitePool,
    window: Window,
    machine: Option<&str>,
) -> sqlx::Result<QuotaAnalytics> {
    let since: Option<String> = sqlx::query_scalar(
        "SELECT MIN(recorded_at) FROM unified_quota_history
          WHERE ?1 IS NULL OR COALESCE(machine_id, '') = ?1",
    )
    .bind(machine)
    .fetch_one(pool)
    .await?;
    let rows: Vec<HistoryRow> = sqlx::query_as(
        "SELECT COALESCE(machine_id, '') AS machine_id, provider, window_name, used_fraction,
                resets_at, fidelity, stale, recorded_at
           FROM unified_quota_history
          WHERE recorded_at >= ?1 AND recorded_at < ?2
            AND (?3 IS NULL OR COALESCE(machine_id, '') = ?3)
          ORDER BY provider, window_name, 1, recorded_at",
    )
    .bind(window.from_bound())
    .bind(window.to_bound())
    .bind(machine)
    .fetch_all(pool)
    .await?;

    let mut series: Vec<QuotaSeries> = Vec::new();
    for row in rows {
        let point = QuotaPoint {
            at: row.recorded_at,
            used_fraction: row.used_fraction,
            resets_at: row.resets_at,
            stale: row.stale != 0,
        };
        match series.last_mut() {
            Some(last)
                if last.provider == row.provider
                    && last.window == row.window_name
                    && last.machine_id == row.machine_id =>
            {
                last.fidelity = row.fidelity;
                last.points.push(point);
            }
            _ => series.push(QuotaSeries {
                machine_id: row.machine_id,
                provider: row.provider,
                window: row.window_name,
                fidelity: row.fidelity,
                points: vec![point],
            }),
        }
    }

    Ok(QuotaAnalytics {
        days: window.days,
        timezone: "UTC",
        since,
        series,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::tests::now;

    async fn quota_point(pool: &SqlitePool, provider: &str, window: &str, at: &str, used: f64) {
        sqlx::query(
            "INSERT INTO quota_history (recorded_at, provider, window_name, used_fraction, fidelity)
             VALUES (?, ?, ?, ?, 'official')",
        )
        .bind(at)
        .bind(provider)
        .bind(window)
        .bind(used)
        .execute(pool)
        .await
        .unwrap();
    }

    /// One series per provider and window, points by `at` ascending; `since` is where the
    /// recorded history begins, even before the window.
    #[tokio::test]
    async fn the_quota_history_is_one_series_per_provider_window_in_time_order() {
        let pool = crate::testdb::fresh_pool().await;
        let window = Window::new(30, now()).unwrap();

        let empty = quota_history(&pool, window, None).await.unwrap();
        assert_eq!((empty.since.clone(), empty.series.len()), (None, 0));
        assert_eq!((empty.days, empty.timezone), (30, "UTC"));

        quota_point(&pool, "claude", "5h", "2026-10-02T10:00:00+00:00", 0.4).await;
        quota_point(&pool, "claude", "5h", "2026-10-01T10:00:00+00:00", 0.2).await;
        quota_point(&pool, "claude", "7d", "2026-10-01T10:00:00+00:00", 0.1).await;
        quota_point(&pool, "codex", "5h", "2026-10-03T10:00:00+00:00", 0.9).await;
        quota_point(&pool, "claude", "5h", "2026-08-01T10:00:00+00:00", 0.7).await; // before the window

        let history = quota_history(&pool, window, None).await.unwrap();

        assert_eq!(history.since.as_deref(), Some("2026-08-01T10:00:00+00:00"));
        let shape: Vec<(&str, &str, Vec<f64>)> = history
            .series
            .iter()
            .map(|s| {
                (
                    s.provider.as_str(),
                    s.window.as_str(),
                    s.points.iter().map(|p| p.used_fraction).collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("claude", "5h", vec![0.2, 0.4]),
                ("claude", "7d", vec![0.1]),
                ("codex", "5h", vec![0.9]),
            ]
        );
        assert_eq!(history.series[0].fidelity, "official");
        assert!(!history.series[0].points[0].stale);
    }

    /// Two nodes' points for the same provider and window are two quotas: two series, each with its
    /// own machine; the filter keeps one.
    #[tokio::test]
    async fn quota_history_from_two_machines_for_the_same_provider_and_window_stays_two_series() {
        let pool = crate::testdb::fresh_pool().await;
        let window = Window::new(30, now()).unwrap();
        let point = |machine: &'static str, at: &'static str, used: f64| {
            let pool = pool.clone();
            async move {
                crate::central::ingest::apply(
                    &pool,
                    &crate::analytics::tests::rules(),
                    machine,
                    crate::central::PROTOCOL_VERSION,
                    &[crate::central::ingest::Item {
                        kind: "quota_history".into(),
                        source_id: format!("claude|5h|{at}"),
                        seq: 1,
                        payload: serde_json::json!({
                            "recorded_at": at, "provider": "claude", "window_name": "5h",
                            "used_fraction": used, "resets_at": null, "fidelity": "official",
                            "stale": 0,
                        }),
                    }],
                )
                .await
                .unwrap();
            }
        };
        point("node-a", "2026-10-01T10:00:00+00:00", 0.2).await;
        point("node-a", "2026-10-02T10:00:00+00:00", 0.4).await;
        point("node-b", "2026-10-01T11:00:00+00:00", 0.9).await;

        let both = quota_history(&pool, window, None).await.unwrap();
        let shape: Vec<(&str, Vec<f64>)> = both
            .series
            .iter()
            .map(|s| {
                (
                    s.machine_id.as_str(),
                    s.points.iter().map(|p| p.used_fraction).collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![("node-a", vec![0.2, 0.4]), ("node-b", vec![0.9])]
        );

        let one = quota_history(&pool, window, Some("node-b")).await.unwrap();
        assert_eq!(one.series.len(), 1);
        assert_eq!(one.series[0].machine_id, "node-b");
        assert!(
            quota_history(&pool, window, Some("nobody"))
                .await
                .unwrap()
                .series
                .is_empty()
        );
    }
}
