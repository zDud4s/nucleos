//! The span-time-per-UTC-day query of the devtime reads, shared by the analytics read
//! (`devtime/store/reads.rs`, in `nucleos-app`) and the node's outbox payload. It lives here
//! because `nucleos-core` cannot read `nucleos-app`, and the node must send exactly the rows the
//! local read produces.

use sqlx::SqlitePool;

/// Milliseconds of span time on one UTC day, for one combination of the columns the page breaks it
/// by.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct SpanDayRow {
    pub day: String,
    pub kind: String,
    pub waste: Option<String>,
    pub rule_id: Option<String>,
    pub lever: Option<String>,
    pub confidence: String,
    /// `main` or `other` (every `agent:*` / `bg:*` lane): only `main` is active time.
    pub lane_class: String,
    pub ms: i64,
}

/// The query in its three forms: `$global`, `$project` with `$filter` spliced in after the window
/// (see the macro of the same name in `devtime/store/reads.rs` for why two forms), and `$session`
/// with `$session_filter`, for the central outbox payload. `$mid` is spliced in between the two
/// passes over the table, so both get the filter.
macro_rules! span_day_forms {
    (
        $global:ident,
        $project:ident,
        $session:ident,
        $head:literal,
        $filter:literal,
        $session_filter:literal,
        $mid:literal,
        $tail:literal $(,)?
    ) => {
        pub const $global: &str = concat!($head, $mid, $tail);
        pub const $project: &str = concat!($head, $filter, $mid, $filter, $tail);
        pub const $session: &str = concat!($head, $session_filter, $mid, $session_filter, $tail);
    };
}

// Span time clipped to `[?1, ?2)` and split at each UTC midnight — see `span_day_rows`.
//
// Two passes, because joining every span to a recursive list of the window's days made SQLite pair
// each span with each day (50,000 spans x 180 days took 20 s in the debug build). A span that
// starts and ends on one day is its own only piece: `one_day` reads those from
// `idx_devtime_spans_day` already in GROUP BY order, so they are summed without a sort. The few
// that cross a midnight (295 of 210,000 on the real database) come from
// `idx_devtime_spans_multiday` and are cut one day at a time by `pieces`. Each piece is the old
// `(min(e, d1) - max(s, d0))` of its day, and `substr(.., 1, 10)` is `date()` for the one stamp
// format written (module doc). The `BETWEEN` repeats what the window already implies, so the index
// is read from the window's first day instead of from the beginning.
span_day_forms!(
    SPAN_DAY_SQL,
    SPAN_DAY_PROJECT_SQL,
    SPAN_DAY_SESSION_SQL,
    "WITH RECURSIVE one_day AS (
         SELECT substr(sp.started_at, 1, 10) AS d, sp.kind, sp.waste, sp.rule_id, sp.lever,
                sp.confidence,
                CASE WHEN sp.lane = 'main' THEN 'main' ELSE 'other' END AS lane_class,
                SUM((julianday(min(sp.ended_at, ?2)) - julianday(max(sp.started_at, ?1)))
                    * 86400000.0) AS ms
         FROM devtime_spans sp
         CROSS JOIN devtime_sessions ss ON ss.session_id = sp.session_id
         WHERE substr(sp.started_at, 1, 10) = substr(sp.ended_at, 1, 10)
           AND substr(sp.started_at, 1, 10) BETWEEN substr(?1, 1, 10) AND substr(?2, 1, 10)
           AND sp.started_at < ?2 AND sp.ended_at > ?1
           AND min(sp.ended_at, ?2) > substr(sp.started_at, 1, 10) || 'T00:00:00.000Z'",
    " AND ss.project_id = ?3",
    " AND sp.session_id = ?3",
    "
         GROUP BY 1, 2, 3, 4, 5, 6, 7
     ),
     clipped AS (
         SELECT sp.kind, sp.waste, sp.rule_id, sp.lever, sp.confidence,
                CASE WHEN sp.lane = 'main' THEN 'main' ELSE 'other' END AS lane_class,
                max(sp.started_at, ?1) AS s, min(sp.ended_at, ?2) AS e
         FROM devtime_spans sp
         CROSS JOIN devtime_sessions ss ON ss.session_id = sp.session_id
         WHERE substr(sp.started_at, 1, 10) <> substr(sp.ended_at, 1, 10)
           AND sp.started_at < ?2 AND sp.ended_at > ?1",
    "
     ),
     pieces(kind, waste, rule_id, lever, confidence, lane_class, d, s, e) AS (
         SELECT kind, waste, rule_id, lever, confidence, lane_class, date(s), s, e
         FROM clipped WHERE e > date(s) || 'T00:00:00.000Z'
         UNION ALL
         SELECT kind, waste, rule_id, lever, confidence, lane_class, date(d, '+1 day'),
                date(d, '+1 day') || 'T00:00:00.000Z', e
         FROM pieces WHERE e > date(d, '+1 day') || 'T00:00:00.000Z'
     ),
     parts AS (
         SELECT d, kind, waste, rule_id, lever, confidence, lane_class, ms FROM one_day
         UNION ALL
         SELECT d, kind, waste, rule_id, lever, confidence, lane_class,
                (julianday(min(e, date(d, '+1 day') || 'T00:00:00.000Z')) - julianday(s))
                    * 86400000.0
         FROM pieces
     )
     SELECT d AS day, kind, waste, rule_id, lever, confidence, lane_class,
            CAST(round(SUM(ms)) AS INTEGER) AS ms
     FROM parts
     GROUP BY d, kind, waste, rule_id, lever, confidence, lane_class
     ORDER BY d",
);

/// Span time of one session clipped to `[since, until)` and split at each UTC midnight: what the
/// node sends to the central. Same query as the project read, filtered to the session.
pub async fn session_span_day_rows(
    pool: &SqlitePool,
    session_id: &str,
    since: &str,
    until: &str,
) -> sqlx::Result<Vec<SpanDayRow>> {
    sqlx::query_as::<_, SpanDayRow>(SPAN_DAY_SESSION_SQL)
        .bind(since)
        .bind(until)
        .bind(session_id)
        .fetch_all(pool)
        .await
}

/// The price bucket of one request: how many of `thresholds` (ascending) its prompt reaches, a
/// prompt being input + cache reads + cache writes. The local read's SQL arms compute the same
/// number (`devtime/store/reads.rs`); a node's payload carries `prompt` instead, so the central
/// buckets it here.
pub fn bucket_of(prompt: i64, thresholds: &[u64]) -> i64 {
    thresholds
        .iter()
        .filter(|threshold| u64::try_from(prompt).is_ok_and(|prompt| prompt >= **threshold))
        .count() as i64
}

#[cfg(test)]
mod tests {
    use super::{SPAN_DAY_SESSION_SQL, bucket_of};

    #[tokio::test]
    async fn the_session_read_goes_through_the_session_index() {
        let pool = crate::testdb::fresh_pool().await;
        let sql = format!("EXPLAIN QUERY PLAN {SPAN_DAY_SESSION_SQL}");
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind("2026-10-01T00:00:00.000Z")
            .bind("2026-10-08T00:00:00.000Z")
            .bind("s1")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.3.contains("idx_devtime_spans_session")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_prompt_reaches_every_threshold_at_or_below_it() {
        assert_eq!(bucket_of(500, &[]), 0);
        assert_eq!(bucket_of(999, &[1000]), 0);
        assert_eq!(bucket_of(1000, &[1000]), 1);
        assert_eq!(bucket_of(5000, &[1000, 2000, 9000]), 2);
    }
}
