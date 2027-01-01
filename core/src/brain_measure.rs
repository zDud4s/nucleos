//! A hand-run measurement of the Brain page's data on a COPY of a real database. Compiled into the
//! HTTP layer's tests (`http_lib.rs`) so it times the real routes. It prints counts, sizes and
//! times, never the text of a lesson or a note.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Instant;

    use axum::body::Body;
    use axum::http::Request;
    use sqlx::SqlitePool;
    use tower::ServiceExt;

    use crate::state::AppState;

    const SCRATCH: &str = r"C:\nucleos-dev\scratch";

    fn state(pool: SqlitePool) -> AppState {
        AppState {
            startup_config: Default::default(),
            token: crate::auth::Token("measure-token".into()),
            pool,
            channels: Default::default(),
            runner: Arc::new(crate::execution::runner::FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: Arc::new(crate::assistants::NoAssistants),
            run_handles: Default::default(),
            run_messages: Default::default(),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: Arc::new(crate::secrets::InMemorySecrets::default()),
            email: Arc::new(crate::state::EmailRuntime::default()),
            voice: Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: Arc::new(crate::council::CouncilRuntime::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    async fn pairs(pool: &SqlitePool, sql: &'static str) -> Vec<(String, i64)> {
        sqlx::query_as(sql).fetch_all(pool).await.unwrap()
    }

    /// Theme ids and member rows: what a second pass must leave as it found it.
    async fn snapshot(pool: &SqlitePool) -> (Vec<i64>, BTreeSet<(i64, String, i64, i64)>) {
        let themes = sqlx::query_scalar("SELECT id FROM themes ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
        let members: Vec<(i64, String, i64, i64)> =
            sqlx::query_as("SELECT theme_id, member_kind, member_id, excluded FROM theme_members")
                .fetch_all(pool)
                .await
                .unwrap();
        (themes, members.into_iter().collect())
    }

    /// One GET through the real router, five times: status, bytes, rows, the `x-total-count`
    /// header when there is one, the first and the median time. Returns the body and that total.
    async fn call(state: &AppState, uri: &str) -> (serde_json::Value, Option<usize>) {
        let mut times = Vec::new();
        let mut answer = Vec::new();
        let mut status = 0;
        let mut total = None;
        for _ in 0..5 {
            let request = Request::builder()
                .uri(uri)
                .header("Authorization", "Bearer measure-token")
                .body(Body::empty())
                .unwrap();
            let router = crate::http::build_router(state.clone());
            let started = Instant::now();
            let response = router.oneshot(request).await.unwrap();
            status = response.status().as_u16();
            total = response
                .headers()
                .get("x-total-count")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<usize>().ok());
            answer = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec();
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        let first = times[0];
        times.sort_by(f64::total_cmp);
        let json: serde_json::Value =
            serde_json::from_slice(&answer).unwrap_or(serde_json::Value::Null);
        println!(
            "GET {uri}: status {status}, {} bytes, rows {:?}, total {total:?}, first {first:.1} ms, median of 5 {:.1} ms",
            answer.len(),
            json.as_array().map(Vec::len),
            times[2]
        );
        (json, total)
    }

    /// Pages `GET /knowledge` the way a page would, until a short page, and says whether every row
    /// the `x-total-count` header announces was loaded. `filter` is empty or ends in `&`.
    async fn load_all(state: &AppState, filter: &str) {
        const PAGE: usize = 500;
        let mut ids = BTreeSet::new();
        let mut pages = 0;
        let total = loop {
            let offset = pages * PAGE;
            let uri = format!("/knowledge?{filter}limit={PAGE}&offset={offset}");
            let (rows, total) = call(state, &uri).await;
            let rows = rows.as_array().expect("the lesson list is an array");
            ids.extend(rows.iter().filter_map(|row| row["id"].as_i64()));
            pages += 1;
            if rows.len() < PAGE {
                break total;
            }
        };
        println!(
            "lesson list {filter:?}: {} distinct rows in {pages} pages; total {total:?}; all loaded {}",
            ids.len(),
            total == Some(ids.len())
        );
    }

    #[tokio::test]
    #[ignore]
    async fn measures_the_brain_page_on_a_copy_of_a_database() {
        let db = std::env::var("NUCLEOS_BRAIN_DB").expect("set NUCLEOS_BRAIN_DB");
        let db = std::fs::canonicalize(db).expect("the database exists");
        let scratch = std::fs::canonicalize(Path::new(SCRATCH)).expect("scratch exists");
        assert!(db.starts_with(&scratch), "refused: not under {SCRATCH}");

        let started = Instant::now();
        let pool = crate::storage::open(&db).await.expect("migrations apply");
        println!("open and migrate: {:.1} s", started.elapsed().as_secs_f64());

        println!(
            "lessons by status: {:?}",
            pairs(
                &pool,
                "SELECT status, COUNT(*) FROM knowledge GROUP BY status"
            )
            .await
        );
        println!(
            "active lessons by source: {:?}",
            pairs(
                &pool,
                "SELECT source, COUNT(*) FROM knowledge WHERE status = 'active' GROUP BY source"
            )
            .await
        );
        let models = pairs(
            &pool,
            "SELECT model, COUNT(*) FROM knowledge_embeddings GROUP BY model ORDER BY 2 DESC",
        )
        .await;
        println!("lesson vectors by model: {models:?}");
        let model = models.first().expect("no lesson vectors").0.clone();
        let with_vector: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM knowledge k WHERE k.status = 'active' AND EXISTS
               (SELECT 1 FROM knowledge_embeddings e WHERE e.knowledge_id = k.id AND e.model = ?)",
        )
        .bind(&model)
        .fetch_one(&pool)
        .await
        .unwrap();
        println!("model used: {model}; active lessons with a vector: {with_vector}");
        println!(
            "distill_queue by status: {:?}",
            pairs(
                &pool,
                "SELECT status, COUNT(*) FROM distill_queue GROUP BY status"
            )
            .await
        );
        println!(
            "distill failures by cause: {:?}",
            pairs(
                &pool,
                "SELECT COALESCE(substr(error, 1, 120), '(none)'), COUNT(*) FROM distill_queue
                  WHERE status = 'failed' GROUP BY 1 ORDER BY 2 DESC LIMIT 15"
            )
            .await
        );
        println!(
            "themes before the pass: {:?}",
            pairs(&pool, "SELECT state, COUNT(*) FROM themes GROUP BY state").await
        );

        // The grouping pass itself: no network, so names are the deterministic ones.
        let started = Instant::now();
        let made = crate::themes::cluster_pass(&pool, &model, chrono::Utc::now())
            .await
            .expect("first pass");
        println!(
            "first pass: {made} themes proposed in {:.1} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        let after_first = snapshot(&pool).await;
        let again = crate::themes::cluster_pass(&pool, &model, chrono::Utc::now())
            .await
            .expect("second pass");
        let after_second = snapshot(&pool).await;
        println!(
            "second pass: {again} themes proposed; themes {} -> {}, member rows {} -> {}, identical {}",
            after_first.0.len(),
            after_second.0.len(),
            after_first.1.len(),
            after_second.1.len(),
            after_first == after_second
        );

        let active: BTreeSet<i64> =
            sqlx::query_scalar("SELECT id FROM knowledge WHERE status = 'active'")
                .fetch_all(&pool)
                .await
                .unwrap()
                .into_iter()
                .collect();
        let live_themes: BTreeSet<i64> =
            sqlx::query_scalar("SELECT id FROM themes WHERE state IN ('proposed', 'accepted')")
                .fetch_all(&pool)
                .await
                .unwrap()
                .into_iter()
                .collect();
        let mut sizes: BTreeMap<i64, usize> = BTreeMap::new();
        let mut covered = BTreeSet::new();
        for member in crate::themes::member_states(&pool, None).await.unwrap() {
            if member.live && live_themes.contains(&member.theme_id) {
                *sizes.entry(member.theme_id).or_default() += 1;
                if member.kind == "knowledge" && active.contains(&member.id) {
                    covered.insert(member.id);
                }
            }
        }
        let mut each: Vec<usize> = sizes.values().copied().collect();
        each.sort_unstable();
        let mut histogram: BTreeMap<usize, usize> = BTreeMap::new();
        for size in &each {
            *histogram.entry(*size).or_default() += 1;
        }
        println!(
            "themes proposed or accepted: {}; live members min {:?} median {:?} max {:?}",
            live_themes.len(),
            each.first(),
            each.get(each.len() / 2),
            each.last()
        );
        println!("size -> themes: {histogram:?}");
        println!(
            "active lessons: {}; covered {} ({:.1}%); ungrouped {}",
            active.len(),
            covered.len(),
            100.0 * covered.len() as f64 / active.len().max(1) as f64,
            active.len() - covered.len()
        );
        println!(
            "lessons in the table: {}",
            count(&pool, "SELECT COUNT(*) FROM knowledge").await
        );

        let state = state(pool.clone());
        call(&state, "/knowledge").await;
        call(&state, "/knowledge?live=true").await;
        load_all(&state, "").await;
        load_all(&state, "live=true&").await;
        call(&state, "/themes?members=true").await;

        // The newest live lesson with a vector of the model in use.
        let source: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT k.id FROM knowledge k
               JOIN knowledge_embeddings e ON e.knowledge_id = k.id
              WHERE k.scope_kind <> 'observation' AND k.{} AND e.model = ?
              ORDER BY k.id DESC LIMIT 1",
            crate::knowledge::LIVE_STATUS_SQL
        )))
        .bind(&model)
        .fetch_one(&pool)
        .await
        .expect("a live lesson with a vector");
        let (related, _) = call(&state, &format!("/knowledge/{source}/related")).await;
        println!(
            "related to one lesson: {:?} returned",
            related["related"].as_array().map(Vec::len)
        );
        let (bulk, _) = call(&state, "/knowledge/related").await;
        println!(
            "related pairs: {:?}; compared {}; items truncated {}; pairs truncated {}",
            bulk["pairs"].as_array().map(Vec::len),
            bulk["compared"],
            bulk["items_truncated"],
            bulk["pairs_truncated"]
        );
        let (needs, _) = call(&state, "/needs-you/counts").await;
        println!("needs-you: {needs}");

        assert_eq!(again, 0, "the second pass proposed themes");
        assert!(after_first == after_second, "the second pass changed rows");
    }
}
