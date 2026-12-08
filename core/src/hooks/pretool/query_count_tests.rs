//! F2 (spec `2026-11-09-arvores-autonomia-design`, AC28): a warm `Read` costs PreToolUse at most two
//! SQL statements. Counted at the driver, not at the cache: sqlx logs every statement as a
//! `sqlx::query` event from the SQLite worker thread, inside the span that was current when the
//! statement was sent, so a process-wide counting layer can tell this test's statements from any
//! other test's by the probe span they run under.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, OnceLock};

use tracing::Instrument;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

use super::*;

const PROBE: &str = "pretool_query_probe";

/// Statements counted per live probe span id.
static COUNTS: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Mutex::default);

struct StatementCounter;

impl<S> Layer<S> for StatementCounter
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let Some(span) = ctx.event_span(event) else {
            return;
        };
        if let Some(probe) = span.scope().find(|span| span.name() == PROBE) {
            *COUNTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(probe.id().into_u64())
                .or_default() += 1;
        }
    }
}

/// The worker thread has no thread-local subscriber, so the counter must be the global one. It
/// only enables `sqlx::query` events and the probe span, so every other test is untouched.
fn install() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let filter = tracing_subscriber::filter::filter_fn(|meta| {
            meta.target() == "sqlx::query" || meta.name() == PROBE
        });
        let _ = tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(StatementCounter.with_filter(filter)),
        );
    });
}

async fn seed_leaf_run(state: &AppState) -> i64 {
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, mode, project_id, cwd, created_at, context_fill)
         VALUES ('x', 'running', 'worktree', 'p', 'C:\\work\\repo', '2026-10-30T00:00:00Z', 1000)",
    )
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let task = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(60)).await });
    state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(run_id, task.abort_handle());
    sqlx::query(
        "INSERT INTO work_nodes
           (id, project_id, root_id, depth, kind, title, goal, status, run_id, created_at,
            updated_at)
         VALUES (?, 'p', ?, 1, 'leaf', 't', 'g', 'running', ?, '2026-10-30T00:00:00Z',
            '2026-10-30T00:00:00Z')",
    )
    .bind(format!("node-{run_id}"))
    .bind(format!("root-{run_id}"))
    .bind(run_id.to_string())
    .execute(&state.pool)
    .await
    .unwrap();
    run_id
}

/// Each call names its own file: three reads of one (path, offset) would be D1 THRASH, whose
/// advisory reads its mode and records a row, which is a loop warning and not the cost of a read.
async fn read(state: &AppState, run_id: i64, file: &str) -> PreToolUseAnswer {
    let payload = PreToolUsePayload {
        run_id,
        tool_name: "Read".to_owned(),
        tool_input: serde_json::json!({ "file_path": format!("C:\\work\\repo\\src\\{file}") }),
        agent_id: None,
        agent_type: None,
        subagent: false,
    };
    let Json(answer) = pretooluse_decision(
        State(state.clone()),
        Extension(Scope::Run(run_id)),
        Json(payload),
    )
    .await;
    answer
}

#[tokio::test]
async fn a_warm_read_costs_at_most_two_statements() {
    install();
    run_cache::set_test_ttl(Duration::from_secs(60));
    let state = crate::channels::testkit::state().await;
    let run_id = seed_leaf_run(&state).await;
    // The cold call fills the cache (and the throttled heartbeat); it is not what F2 bounds.
    assert_eq!(
        read(&state, run_id, "cold.rs").await.decision.decision,
        "allow"
    );

    for call in 0..2 {
        let probe = tracing::info_span!(PROBE);
        let id = probe
            .id()
            .expect("the counting subscriber must be the global one")
            .into_u64();
        let answer = read(&state, run_id, &format!("warm{call}.rs"))
            .instrument(probe.clone())
            .await;
        assert_eq!(
            answer.decision.decision, "allow",
            "warm read {call}: {}",
            answer.decision.reason
        );
        let statements = COUNTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id)
            .unwrap_or_default();
        // At least one: the shadow-decision INSERT of an in-flight worktree run always runs, so a
        // zero means the probe saw nothing, not that the call was free.
        assert!(
            (1..=2).contains(&statements),
            "warm read {call} ran {statements} statements; F2 allows 2"
        );
        drop(probe);
    }
    run_cache::set_test_ttl(Duration::ZERO);
}
