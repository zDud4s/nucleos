//! The operations view's read API (diagramas vivos §4.2, §4.3, §4.5): one aggregate, one live
//! stream and the heavy broker's state. The frontend codes against this comment.
//!
//! All three routes take the control token or an Admin key, like the `/fleet` routes. A remote
//! machine is read by calling the same route on that machine; there is no daemon-side relay.
//!
//! # `GET /ops/snapshot`
//!
//! ```json
//! {"seq": 42, "generated_at": "2026-12-15T10:00:00+00:00",
//!  "stages": [{"stage": "run", "count": 2, "oldest_age_s": 310,
//!              "items": [{"id": "17", "kind": "run", "title": "fix the parser",
//!                         "state": "awaiting_approval", "age_s": 310, "cause": "approval"}]}]}
//! ```
//!
//! `seq` is the last `state_transitions.seq` when the read began (0 = none yet). `stages` always
//! holds all ten, in this order, empty ones included: `inbox`, `run`, `job`, `tree`, `gate`,
//! `merge-queue`, `held`, `master`, `postgate`, `incident`. `count` is the full number; `items` is
//! oldest first and capped at 100. `oldest_age_s` is `null` for an empty stage. `id` is a string,
//! unique together with `kind`. `cause` is `null` or a word saying why the item is not moving.
//!
//! | stage | `kind` | `id` | what is in it | `cause` |
//! |---|---|---|---|---|
//! | `inbox` | `task` | task_claims.id | declared tasks `open`, `claimed`, `probing` | `unclaimed`, `probe` |
//! | `run` | `run` | runs.id | runs with no job, `running` or `awaiting_approval` | `approval` |
//! | `job` | `job` | jobs.id | jobs `running`, `awaiting_approval`, `waiting` | `approval`, `wait` |
//! | `tree` | `branch` | `<tree id>/<branch>` | branches of unfinished trees | `queue`, `slot`, `decision`, `merge` |
//! | `gate` | `branch`, `vcs` | as above, vcs_requests.id | branches `gating`/`red`, requests `awaiting_gate` | `red`, `gate` |
//! | `merge-queue` | `vcs` | vcs_requests.id | requests `queued`, `running` | `queue` |
//! | `held` | `vcs` | vcs_requests.id | requests waiting for a person | `approval`, `decision` |
//! | `master` | `vcs` | vcs_requests.id | merges that succeeded in the last 24 h (`state` = `landed`) | `null` |
//! | `postgate` | `postgate` | project id | `probing`, `running` or `red` | `red` |
//! | `incident` | `incident` | task_claims.id | incidents `open`, `claimed`, `probing` | `unclaimed`, `probe` |
//!
//! A branch's `age_s` counts from its tree's last update. A held postgate is not persisted, so it
//! does not show.
//!
//! # `GET /ops/live[?since=<seq>]`
//!
//! `application/x-ndjson`, one object per line, discriminated by `t`:
//!
//! - `{"t":"snapshot", ...}`: the `/ops/snapshot` body plus `t`. Replace everything with it.
//! - `{"t":"transition","seq":43,"at":"…","entity_kind":"run","entity_id":"17",
//!   "from_state":"running","to_state":"completed","cause":"…","run_id":17}` (`from_state` and
//!   `run_id` may be `null`). `seq` grows; one the snapshot already reflects may arrive again.
//! - `{"t":"heartbeat"}`: after 15 s of silence.
//!
//! Without `since` the first line is a snapshot. With `since` (the last `seq` the client holds) the
//! missed transitions are replayed; if that `seq` is unknown, pruned or more than 1000 rows behind,
//! a snapshot comes instead. A reader too slow for the stream also gets a fresh snapshot.
//!
//! Only runs and vcs requests write transitions today. For the other stages, fetch
//! `/ops/snapshot` again.
//!
//! # `GET /ops/heavy`
//!
//! The JSON of `python scripts/heavy.py status --json` (`capacity`, `held_weight`, `queue`,
//! `slots`, `locks`), cached for 3 s. `503 {"error": "…"}` when the script cannot be run.

// This file is loaded by a `#[path]` from `fleet/route.rs`, so its children need one too.
#[path = "ops/hub.rs"]
mod hub;
#[path = "ops/snapshot.rs"]
mod snapshot;

use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Extension, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::io::ReaderStream;

use crate::state::AppState;

const HEARTBEAT: Duration = Duration::from_secs(15);
const HEARTBEAT_LINE: &str = "{\"t\":\"heartbeat\"}\n";
const HEAVY_TTL: Duration = Duration::from_secs(3);
const HEAVY_TIMEOUT: Duration = Duration::from_secs(10);

/// What the three routes share; one per router.
#[derive(Default)]
struct Ops {
    hub: Arc<hub::OpsHub>,
    heavy: HeavyCache,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/ops/live", get(get_live))
        .route("/ops/snapshot", get(get_snapshot))
        .route("/ops/heavy", get(get_heavy))
        .layer(Extension(Arc::new(Ops::default())))
}

#[derive(serde::Deserialize)]
struct LiveQuery {
    since: Option<i64>,
}

async fn get_live(
    State(state): State<AppState>,
    Extension(ops): Extension<Arc<Ops>>,
    Query(query): Query<LiveQuery>,
) -> Response {
    let subscription = match ops.hub.subscribe(&state.pool, query.since).await {
        Ok(subscription) => subscription,
        Err(error) => return failed(error),
    };
    let (writer, reader) = tokio::io::duplex(64 * 1024);
    tokio::spawn(pump(subscription, writer));
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(ReaderStream::new(reader)),
    )
        .into_response()
}

/// Copies the subscription to the response, adding heartbeats. Ends, and so unsubscribes, when the
/// client goes away: a write fails, at the latest on the next heartbeat.
async fn pump(mut subscription: hub::Subscription, mut writer: impl AsyncWrite + Unpin) {
    loop {
        let written = match tokio::time::timeout(HEARTBEAT, subscription.next()).await {
            Ok(Some(line)) => writer.write_all(line.as_bytes()).await,
            Ok(None) => return,
            Err(_) => writer.write_all(HEARTBEAT_LINE.as_bytes()).await,
        };
        if written.is_err() {
            return;
        }
    }
}

async fn get_snapshot(State(state): State<AppState>) -> Response {
    match snapshot::read(&state.pool).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => failed(error),
    }
}

fn failed(error: sqlx::Error) -> Response {
    tracing::warn!(%error, "ops: database read failed");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn get_heavy(Extension(ops): Extension<Arc<Ops>>) -> Response {
    match ops.heavy.get_or(run_heavy_status).await {
        Ok(status) => Json(status).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": error })),
        )
            .into_response(),
    }
}

/// The last good answer. The lock is held while fetching, so callers arriving together start one
/// process. A failure is not cached.
#[derive(Default)]
struct HeavyCache(tokio::sync::Mutex<Option<(Instant, Value)>>);

impl HeavyCache {
    async fn get_or<F, Fut>(&self, fetch: F) -> Result<Value, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        let mut cached = self.0.lock().await;
        if let Some((at, value)) = cached.as_ref()
            && at.elapsed() < HEAVY_TTL
        {
            return Ok(value.clone());
        }
        let value = fetch().await?;
        *cached = Some((Instant::now(), value.clone()));
        Ok(value)
    }
}

/// `NUCLEOS_HEAVY_SCRIPT`, else `scripts/heavy.py` under the daemon's working directory: the rule
/// `execution::capacity_auto` probes by.
fn heavy_script() -> Option<PathBuf> {
    if let Some(script) = std::env::var_os("NUCLEOS_HEAVY_SCRIPT").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(script));
    }
    let script = std::env::current_dir()
        .ok()?
        .join("scripts")
        .join("heavy.py");
    script.is_file().then_some(script)
}

async fn run_heavy_status() -> Result<Value, String> {
    let script = heavy_script().ok_or_else(|| "scripts/heavy.py not found".to_string())?;
    let mut command = tokio::process::Command::new("python");
    command
        .arg(script)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = tokio::time::timeout(HEAVY_TIMEOUT, command.output())
        .await
        .map_err(|_| "heavy.py timed out".to_string())?
        .map_err(|error| format!("heavy.py did not start: {error}"))?;
    if !output.status.success() {
        return Err(format!("heavy.py failed: {}", output.status));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("heavy.py answered no JSON: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn heavy_cache_fetches_once_within_the_ttl_and_again_after_it() {
        let cache = HeavyCache::default();
        let first = cache.get_or(|| async { Ok(json!(1)) }).await;
        let cached = cache.get_or(|| async { Ok(json!(2)) }).await;
        assert_eq!((first, cached), (Ok(json!(1)), Ok(json!(1))));

        tokio::time::advance(HEAVY_TTL).await;
        let fresh = cache.get_or(|| async { Ok(json!(3)) }).await;
        assert_eq!(fresh, Ok(json!(3)));
    }

    #[tokio::test]
    async fn heavy_cache_does_not_keep_a_failure() {
        let cache = HeavyCache::default();
        let failed = cache.get_or(|| async { Err("down".to_string()) }).await;
        assert_eq!(failed, Err("down".to_string()));
        assert_eq!(cache.get_or(|| async { Ok(json!(1)) }).await, Ok(json!(1)));
    }
}
