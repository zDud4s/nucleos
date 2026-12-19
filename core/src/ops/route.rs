//! The HTTP side of [`crate::ops`]. The hub and the heavy cache hang off the router itself, one of
//! each per daemon.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Extension, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use super::heavy::{self, HeavyCache};
use super::hub::{OpsHub, Subscription};
use super::snapshot;
use crate::state::AppState;

const HEARTBEAT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Shared {
    hub: OnceLock<Arc<OpsHub>>,
    heavy: Arc<HeavyCache>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/ops/live", get(get_live))
        .route("/ops/snapshot", get(get_snapshot))
        .route("/ops/heavy", get(get_heavy))
        .route(
            "/ops/queue/prioritize",
            post(super::machine::post_prioritize),
        )
        .layer(Extension(Arc::new(Shared::default())))
}

#[derive(serde::Deserialize)]
struct LiveQuery {
    since: Option<i64>,
}

async fn get_live(
    State(state): State<AppState>,
    Extension(shared): Extension<Arc<Shared>>,
    Query(query): Query<LiveQuery>,
) -> Response {
    let hub = shared
        .hub
        .get_or_init(|| OpsHub::with_heavy(state.pool.clone(), shared.heavy.clone()));
    let subscription = match hub.subscribe(query.since).await {
        Ok(subscription) => subscription,
        Err(error) => return failed(error),
    };
    let (writer, reader) = tokio::io::duplex(64 * 1024);
    tokio::spawn(pump(subscription, writer, HEARTBEAT));
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(ReaderStream::new(reader)),
    )
        .into_response()
}

/// Writes the subscription's lines, and a heartbeat after `idle` without one, until the reader
/// goes away.
async fn pump(mut subscription: Subscription, mut writer: impl AsyncWrite + Unpin, idle: Duration) {
    loop {
        let line = tokio::select! {
            line = subscription.next() => match line {
                Some(line) => line,
                None => return,
            },
            () = tokio::time::sleep(idle) => Arc::from(r#"{"t":"heartbeat"}"#),
        };
        if writer.write_all(line.as_bytes()).await.is_err()
            || writer.write_all(b"\n").await.is_err()
        {
            return;
        }
    }
}

async fn get_snapshot(
    State(state): State<AppState>,
    Extension(shared): Extension<Arc<Shared>>,
) -> Response {
    let heavy = heavy::for_snapshot(&shared.heavy).await;
    match snapshot::collect(&state.pool).await {
        Ok(snapshot) => Json(snapshot.with_machine(heavy.as_ref())).into_response(),
        Err(error) => failed(error),
    }
}

async fn get_heavy(Extension(shared): Extension<Arc<Shared>>) -> Response {
    match shared.heavy.get(heavy::status).await {
        Ok(status) => Json(status).into_response(),
        Err(error) => {
            tracing::warn!(%error, "ops: heavy status unavailable");
            (StatusCode::SERVICE_UNAVAILABLE, error).into_response()
        }
    }
}

fn failed(error: sqlx::Error) -> Response {
    tracing::error!(%error, "ops: could not read the database");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn the_live_stream_writes_the_snapshot_then_heartbeats() {
        let pool = crate::testdb::fresh_pool().await;
        let subscription = OpsHub::new(pool).subscribe(None).await.unwrap();
        let (writer, reader) = tokio::io::duplex(64 * 1024);
        tokio::spawn(pump(subscription, writer, Duration::from_millis(20)));
        let mut lines = BufReader::new(reader).lines();

        let first = lines.next_line().await.unwrap().unwrap();
        let second = lines.next_line().await.unwrap().unwrap();

        assert!(first.contains(r#""t":"snapshot""#), "{first}");
        assert_eq!(second, r#"{"t":"heartbeat"}"#);
    }
}
