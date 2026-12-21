//! `GET /decisions/events`: listening on the decision trigger (`decision_events`), by long-poll or SSE.
//!
//! The route sits behind the same `require_token` middleware as the rest of the API (401 without a
//! token) and is in no scope table of `auth.rs`: the control token and an Admin key reach it.
//!
//! - **Long-poll** (default): `{"events":[...],"last_seq":N,"truncated":false}`. Returns at once when
//!   there are events with `seq > since`; otherwise waits up to `wait` seconds (default and maximum
//!   [`MAX_WAIT_SECS`]) and returns an empty list. `last_seq` advances over events the filters
//!   dropped, so the client resumes from it without rescanning.
//! - **SSE** (`Accept: text/event-stream`): one `id: <seq>` + `data: <json>` frame per event and a
//!   `: ping` comment every [`PING_SECS`] seconds. `Last-Event-ID` is `since`.
//!
//! `since` omitted means "from the current end" (only new events); `since=0` is the retained history.
//! Filters: `owner_only=<bool>`, `kind=<k>` (several through commas: `kind=a,b`),
//! `class=<c>` (triage class, commas too: `class=technical,owner`; an unclassified event passes).

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use tokio::io::{AsyncWriteExt, DuplexStream};

use crate::decision_events::store::{self, Filter};
use crate::state::AppState;

/// Longest a long-poll waits, and its default.
const MAX_WAIT_SECS: u64 = 55;
/// Silence between two SSE `: ping` comments.
const PING_SECS: u64 = 20;
/// Most events one read returns.
const PAGE_LIMIT: usize = 500;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/decisions/events", get(get_events))
}

#[derive(Deserialize, Default)]
struct EventsQuery {
    since: Option<i64>,
    #[serde(default)]
    owner_only: bool,
    kind: Option<String>,
    /// Triage classes to keep (`class=technical,owner`); an event with no class always passes.
    class: Option<String>,
    wait: Option<u64>,
}

impl EventsQuery {
    fn filter(&self) -> Filter {
        Filter {
            owner_only: self.owner_only,
            kinds: self
                .kind
                .iter()
                .flat_map(|k| k.split(','))
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_owned)
                .collect(),
            classes: self
                .class
                .iter()
                .flat_map(|c| c.split(','))
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect(),
        }
    }
}

/// `Last-Event-ID` wins over `?since=` (a reconnecting `EventSource` keeps its original URL).
fn requested_since(query: &EventsQuery, headers: &HeaderMap) -> Option<i64> {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i64>().ok())
        .or(query.since)
        .map(|s| s.max(0))
}

fn wants_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"))
}

async fn get_events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let filter = query.filter();
    let since = match requested_since(&query, &headers) {
        Some(since) => since,
        None => match store::latest_seq(&state.pool).await {
            Ok(seq) => seq,
            Err(error) => return failed(error),
        },
    };
    if wants_sse(&headers) {
        let reader = sse_reader(
            state.pool.clone(),
            since,
            filter,
            Duration::from_secs(PING_SECS),
        );
        let mut out = HeaderMap::new();
        out.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/event-stream"),
        );
        out.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache"),
        );
        return (
            out,
            axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        )
            .into_response();
    }
    let wait = Duration::from_secs(query.wait.unwrap_or(MAX_WAIT_SECS).min(MAX_WAIT_SECS));
    match store::wait_for_events(&state.pool, since, PAGE_LIMIT, &filter, wait).await {
        Ok(page) => Json(page).into_response(),
        Err(error) => failed(error),
    }
}

fn failed(error: sqlx::Error) -> Response {
    tracing::warn!(%error, "decision events read failed");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// The SSE byte stream: a task writes frames into one end of a pipe until the client drops the
/// other. A write error (client gone) ends the task.
fn sse_reader(pool: sqlx::SqlitePool, since: i64, filter: Filter, ping: Duration) -> DuplexStream {
    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut since = since;
        loop {
            let page = match store::wait_for_events(&pool, since, PAGE_LIMIT, &filter, ping).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(%error, "decision events SSE read failed");
                    break;
                }
            };
            let mut chunk = String::new();
            for event in &page.events {
                chunk.push_str(&format!("id: {}\ndata: {}\n\n", event.seq, event.to_json()));
            }
            if page.events.is_empty() {
                chunk.push_str(": ping\n\n");
            }
            since = page.last_seq;
            if writer.write_all(chunk.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    reader
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use tokio::io::AsyncReadExt;
    use tower::ServiceExt;

    use super::*;
    use crate::decision_events::{detector, kick};
    use crate::http::build_router;
    use crate::http::tests::test_state;

    async fn put(pool: &sqlx::SqlitePool, id: &str, question: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES (?, 't', 'n', ?, NULL, 'test', ?, 'open')",
        )
        .bind(id)
        .bind(question)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
        detector::run_once(pool).await.unwrap();
    }

    async fn get_json(state: &AppState, uri: &str, token: bool) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().uri(uri);
        if token {
            req = req.header("Authorization", "Bearer test-token");
        }
        let res = build_router(state.clone())
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn without_a_token_the_route_answers_401() {
        let state = test_state().await;
        let (status, _) = get_json(&state, "/decisions/events?since=0&wait=0", false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn since_returns_only_newer_events() {
        let state = test_state().await;
        put(&state.pool, "d1", "first").await;
        put(&state.pool, "d2", "second").await;
        let (status, all) = get_json(&state, "/decisions/events?since=0&wait=0", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(all["events"].as_array().unwrap().len(), 2);
        let first = all["events"][0]["seq"].as_i64().unwrap();
        let uri = format!("/decisions/events?since={first}&wait=0");
        let (_, rest) = get_json(&state, &uri, true).await;
        assert_eq!(rest["events"].as_array().unwrap().len(), 1);
        assert_eq!(rest["events"][0]["decision_id"], "d2");
        assert_eq!(rest["last_seq"], all["last_seq"]);
    }

    #[tokio::test]
    async fn omitted_since_starts_at_the_current_end() {
        let state = test_state().await;
        put(&state.pool, "d1", "old").await;
        let (_, body) = get_json(&state, "/decisions/events?wait=0", true).await;
        assert!(body["events"].as_array().unwrap().is_empty());
        assert_eq!(body["last_seq"], 1);
    }

    #[tokio::test]
    async fn long_poll_is_woken_by_a_new_event() {
        let state = test_state().await;
        let end = store::latest_seq(&state.pool).await.unwrap();
        let waiter = {
            let state = state.clone();
            tokio::spawn(async move {
                let uri = format!("/decisions/events?since={end}&wait=20");
                get_json(&state, &uri, true).await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        put(&state.pool, "d1", "wake me").await;
        kick::notify();
        let (_, body) = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("the long-poll must wake well before its wait")
            .unwrap();
        assert_eq!(body["events"][0]["decision_id"], "d1");
    }

    #[tokio::test]
    async fn long_poll_times_out_with_an_empty_list() {
        let state = test_state().await;
        let started = std::time::Instant::now();
        let (status, body) = get_json(&state, "/decisions/events?since=0&wait=1", true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["events"].as_array().unwrap().is_empty());
        assert_eq!(body["last_seq"], 0);
        assert!(started.elapsed() >= Duration::from_millis(900));
    }

    #[tokio::test]
    async fn last_seq_advances_over_filtered_events() {
        let state = test_state().await;
        put(&state.pool, "d1", "plain question").await;
        let uri = "/decisions/events?since=0&kind=no_such_kind&wait=0";
        let (_, body) = get_json(&state, uri, true).await;
        assert!(body["events"].as_array().unwrap().is_empty());
        assert_eq!(body["last_seq"], 1, "the client must not rescan an event");
    }

    #[tokio::test]
    async fn sse_frames_carry_id_and_data_and_ping() {
        let state = test_state().await;
        put(&state.pool, "d1", "streamed").await;
        let mut reader = sse_reader(
            state.pool.clone(),
            0,
            Filter::default(),
            Duration::from_millis(100),
        );
        let mut text = String::new();
        let mut buf = [0u8; 4096];
        while !(text.contains("data: {") && text.contains(": ping")) {
            let n = tokio::time::timeout(Duration::from_secs(5), reader.read(&mut buf))
                .await
                .expect("the stream must keep producing frames")
                .unwrap();
            assert!(n > 0, "the stream ended");
            text.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(text.starts_with("id: 1\ndata: {"), "got {text:?}");
        assert!(text.contains("\"decision_id\":\"d1\""));
    }

    #[tokio::test]
    async fn last_event_id_is_since_and_sse_is_negotiated_by_accept() {
        let state = test_state().await;
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", "7".parse().unwrap());
        let query = EventsQuery {
            since: Some(2),
            ..Default::default()
        };
        assert_eq!(requested_since(&query, &headers), Some(7));
        assert_eq!(requested_since(&query, &HeaderMap::new()), Some(2));
        let none = requested_since(&EventsQuery::default(), &HeaderMap::new());
        assert_eq!(none, None);

        let res = build_router(state)
            .oneshot(
                Request::builder()
                    .uri("/decisions/events?since=0")
                    .header("Authorization", "Bearer test-token")
                    .header("Accept", "text/event-stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    }

    #[tokio::test]
    async fn sse_with_last_event_id_streams_only_later_events() {
        use axum::body::HttpBody;

        let state = test_state().await;
        for id in ["d1", "d2", "d3"] {
            put(&state.pool, id, "streamed").await;
        }
        let first = store::read_since(&state.pool, 0, 1, &Filter::default())
            .await
            .unwrap()
            .events[0]
            .seq;
        // `since=0` in the URL: the header has to win over it, as on an `EventSource` reconnect.
        let request = Request::builder()
            .uri("/decisions/events?since=0")
            .header("Authorization", "Bearer test-token")
            .header("Accept", "text/event-stream")
            .header("Last-Event-ID", first.to_string())
            .body(Body::empty())
            .unwrap();
        let res = build_router(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let mut body = res.into_body();
        let mut text = String::new();
        while !(text.contains("\"decision_id\":\"d3\"") && text.ends_with("\n\n")) {
            let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx));
            let frame = tokio::time::timeout(Duration::from_secs(5), frame)
                .await
                .expect("the stream must deliver the later events")
                .expect("the stream ended")
                .unwrap();
            if let Ok(data) = frame.into_data() {
                text.push_str(&String::from_utf8_lossy(&data));
            }
        }
        assert!(
            text.starts_with(&format!("id: {}\n", first + 1)),
            "{text:?}"
        );
        assert!(text.contains("\"decision_id\":\"d2\""));
        assert!(!text.contains("\"decision_id\":\"d1\""), "{text:?}");
    }
}
