//! `POST /context/entries`: what the `memory_append`, `decision_append` and `context_list` MCP tools
//! call. The project is the one the caller's worktree belongs to, resolved as `record` does, so a
//! model never names the project it writes into. Each append stores one entry and then regenerates
//! the files, so `memory.md` and `decisions.md` reflect it before the call returns.

use std::path::Path;
use std::time::Instant;

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::entries::{self, AppendError, Entry, EntryKind};
use super::{quality, view};
use crate::auth::Scope;
use crate::execution::git_exec::OPERATION_TIMEOUT;
use crate::state::AppState;
use crate::verify::{Caller, resolve_worktree};

/// The route the tools call; `Scope::Run` reaches it for the reason it reaches `/workflow/records`.
pub const CONTEXT_ROUTE: &str = "/context/entries";

/// The body of `POST /context/entries`.
#[derive(Debug, Clone, Deserialize)]
pub struct ContextArgs {
    /// Required for the owner; a run may omit it and may only name its own.
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    MemoryAppend {
        topic: String,
        body: String,
        #[serde(default)]
        supersedes: Option<Vec<String>>,
    },
    DecisionAppend {
        decision: String,
        why: String,
        consequence: String,
        revisit: String,
        #[serde(default)]
        supersedes: Option<Vec<String>>,
    },
    List {
        kind: String,
        #[serde(default)]
        topic: Option<String>,
    },
}

type Failure = (StatusCode, String);

fn bad(message: impl Into<String>) -> Failure {
    (StatusCode::BAD_REQUEST, message.into())
}

fn single_line(name: &str, value: &str) -> Result<(), Failure> {
    if value.contains('\n') || value.contains('\r') {
        return Err(bad(format!("{name} is one line: it has a line break")));
    }
    Ok(())
}

/// What the call checks before it looks at any worktree: line breaks and blank decision fields.
fn validate(op: &Op) -> Result<(), Failure> {
    match op {
        Op::MemoryAppend { topic, body, .. } => {
            single_line("topic", topic)?;
            single_line("body", body)
        }
        Op::DecisionAppend {
            decision,
            why,
            consequence,
            revisit,
            ..
        } => {
            for (name, value) in [
                ("decision", decision),
                ("why", why),
                ("consequence", consequence),
                ("revisit", revisit),
            ] {
                single_line(name, value)?;
                if value.trim().is_empty() {
                    return Err(bad(format!("{name} is empty")));
                }
            }
            Ok(())
        }
        Op::List { kind, .. } => EntryKind::parse(kind)
            .map(|_| ())
            .ok_or_else(|| bad("kind is memory or decision")),
    }
}

/// The five-line block a decision entry stores, dated today.
fn decision_block(decision: &str, why: &str, consequence: &str, revisit: &str) -> String {
    format!(
        "- Date: {}\n- Decision: {}\n- Why: {}\n- Consequence: {}\n- Revisit conditions: {}",
        chrono::Utc::now().format("%Y-%m-%d"),
        decision.trim(),
        why.trim(),
        consequence.trim(),
        revisit.trim()
    )
}

fn append_failure(error: AppendError) -> Failure {
    match error {
        AppendError::Storage(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not store the entry: {e}"),
        ),
        AppendError::UnknownSuperseded(_) => (StatusCode::NOT_FOUND, error.to_string()),
        other => (StatusCode::UNPROCESSABLE_ENTITY, other.to_string()),
    }
}

fn listed(e: &Entry) -> Value {
    json!({
        "entry_id": e.entry_id,
        "topic": e.topic,
        "body": e.body,
        "created_at": e.created_at,
    })
}

/// The quality rules of a memory fact: short, about the project rather than one person's machine,
/// and under a tag the project declared (an unknown one is never found by the phase that needs it).
fn check_fact(state_dir: &Path, topic: &str, body: &str) -> Result<(), Failure> {
    let refuse = |message: String| Err((StatusCode::UNPROCESSABLE_ENTITY, message));
    if body.chars().count() > quality::MAX_MEMORY_CHARS {
        return refuse(format!(
            "a memory fact has at most {} characters: say one thing, or split it",
            quality::MAX_MEMORY_CHARS
        ));
    }
    if quality::names_a_home(body) {
        return refuse(
            "the fact names a home folder, which is wrong on every other machine: use a path \
             relative to the project"
                .to_owned(),
        );
    }
    let declared = std::fs::read_to_string(state_dir.join(view::MEMORY_FILE))
        .map(|text| quality::vocabulary(&text))
        .unwrap_or_default();
    if !declared.is_empty() && !declared.iter().any(|tag| tag == topic) {
        return refuse(format!(
            "topic `{topic}` is not in the project's vocabulary: {}",
            declared.join(", ")
        ));
    }
    Ok(())
}

/// Runs one validated operation against a project whose files live in `state_dir`.
pub async fn apply(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    op: &Op,
) -> Result<Value, Failure> {
    let (kind, topic, body, supersedes) = match op {
        Op::List { kind, topic } => {
            let kind = EntryKind::parse(kind).ok_or_else(|| bad("kind is memory or decision"))?;
            let rows = entries::live(pool, project_id, kind)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let rows: Vec<Value> = rows
                .iter()
                .filter(|e| topic.as_deref().is_none_or(|t| e.topic == t))
                .map(listed)
                .collect();
            return Ok(Value::Array(rows));
        }
        Op::MemoryAppend {
            topic,
            body,
            supersedes,
        } => (
            EntryKind::Memory,
            topic.clone(),
            body.clone(),
            supersedes.clone(),
        ),
        Op::DecisionAppend {
            decision,
            why,
            consequence,
            revisit,
            supersedes,
        } => (
            EntryKind::Decision,
            String::new(),
            decision_block(decision, why, consequence, revisit),
            supersedes.clone(),
        ),
    };
    if let Some(reason) = crate::central::readonly::refusal(pool, project_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err((StatusCode::CONFLICT, reason));
    }
    let supersedes = supersedes.unwrap_or_default();
    if kind == EntryKind::Memory {
        check_fact(state_dir, &topic, &body)?;
    }
    if supersedes.is_empty() {
        let live = entries::live(pool, project_id, kind)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(same) = quality::already_said(&live, kind, &topic, &body) {
            return Ok(json!({ "entry_id": same.entry_id, "already_known": true }));
        }
    }
    let entry = entries::append(pool, project_id, kind, &topic, &body, &supersedes)
        .await
        .map_err(append_failure)?;
    view::ensure(pool, project_id, state_dir)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "entry {} is stored but the files were not regenerated: {e}",
                    entry.entry_id
                ),
            )
        })?;
    Ok(json!({ "entry_id": entry.entry_id }))
}

/// Validates, resolves the caller's project as `verify` does, and applies the operation.
pub async fn call(
    pool: &SqlitePool,
    machine_root: Option<&Path>,
    caller: Caller,
    args: &ContextArgs,
) -> Result<Value, Failure> {
    validate(&args.op)?;
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let (_root, project_id) = resolve_worktree(pool, caller, args.worktree.as_deref(), deadline)
        .await
        .map_err(|error| (error.status(), error.message().to_owned()))?;
    let state_dir = machine_root
        .and_then(|root| crate::project::state::dir(root, &project_id))
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "this machine has no state directory for the project".to_owned(),
            )
        })?;
    apply(pool, &project_id, &state_dir, &args.op).await
}

/// `POST /context/entries`: the owner and one autonomous run, as for `/workflow/records`.
pub async fn post_context(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(args): Json<ContextArgs>,
) -> Result<Json<Value>, Failure> {
    let caller = Caller::from_scope(&scope).ok_or_else(|| {
        (
            StatusCode::FORBIDDEN,
            "this key cannot write the project's context".to_owned(),
        )
    })?;
    call(
        &state.pool,
        state.machine_config_root.as_deref(),
        caller,
        &args,
    )
    .await
    .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(topic: &str, body: &str) -> Op {
        Op::MemoryAppend {
            topic: topic.to_owned(),
            body: body.to_owned(),
            supersedes: None,
        }
    }

    fn decision(field: &str) -> Op {
        Op::DecisionAppend {
            decision: format!("pick sqlite{field}"),
            why: "simple".to_owned(),
            consequence: "none".to_owned(),
            revisit: "never".to_owned(),
            supersedes: None,
        }
    }

    #[tokio::test]
    async fn memory_append_writes_an_entry_and_regenerates_the_file() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let out = apply(&pool, "p", dir.path(), &memory("storage", "uses sqlite"))
            .await
            .unwrap();
        let id = out["entry_id"].as_str().unwrap().to_owned();
        let text = std::fs::read_to_string(dir.path().join("memory.md")).unwrap();
        assert!(text.contains("[storage] uses sqlite"), "{text}");
        let listed = apply(
            &pool,
            "p",
            dir.path(),
            &Op::List {
                kind: "memory".to_owned(),
                topic: Some("storage".to_owned()),
            },
        )
        .await
        .unwrap();
        assert_eq!(listed[0]["entry_id"], id);
        assert_eq!(listed[0]["body"], "uses sqlite");
    }

    #[tokio::test]
    async fn a_fact_already_known_is_not_written_twice() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let first = apply(&pool, "p", dir.path(), &memory("db", "uses sqlite"))
            .await
            .unwrap();
        let again = apply(&pool, "p", dir.path(), &memory("db", "Uses  SQLite."))
            .await
            .unwrap();
        assert_eq!(again["entry_id"], first["entry_id"]);
        assert_eq!(again["already_known"], true);
        apply(&pool, "p", dir.path(), &decision("")).await.unwrap();
        let same = apply(&pool, "p", dir.path(), &decision("")).await.unwrap();
        assert_eq!(same["already_known"], true);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM context_entries")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[tokio::test]
    async fn a_fact_that_would_not_serve_the_others_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("memory.md"),
            "# M\n\n## Topic vocabulary\n\n```\nbuild\n```\n\n```\n(none)\n```\n\n## Entries\n",
        )
        .unwrap();
        for (op, says) in [
            (memory("misc", "x"), "vocabulary: build"),
            (memory("build", "see C:/Users/ana/app"), "home folder"),
            (memory("build", &"x".repeat(401)), "400 characters"),
        ] {
            let (status, message) = apply(&pool, "p", dir.path(), &op).await.unwrap_err();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(message.contains(says), "{message}");
        }
        apply(&pool, "p", dir.path(), &memory("build", "uses cargo"))
            .await
            .unwrap();
        // The vocabulary survives the render, so the rule holds for the next write too.
        let refused = apply(&pool, "p", dir.path(), &memory("misc", "y")).await;
        assert!(refused.is_err());
    }

    #[tokio::test]
    async fn a_correction_is_an_append_that_supersedes() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let first = apply(&pool, "p", dir.path(), &memory("storage", "uses mysql"))
            .await
            .unwrap();
        let fixed = Op::MemoryAppend {
            topic: "storage".to_owned(),
            body: "uses sqlite".to_owned(),
            supersedes: Some(vec![first["entry_id"].as_str().unwrap().to_owned()]),
        };
        apply(&pool, "p", dir.path(), &fixed).await.unwrap();
        let text = std::fs::read_to_string(dir.path().join("memory.md")).unwrap();
        assert!(
            text.contains("uses sqlite") && !text.contains("uses mysql"),
            "{text}"
        );
        let unknown = Op::MemoryAppend {
            topic: "storage".to_owned(),
            body: "x".to_owned(),
            supersedes: Some(vec!["nope".to_owned()]),
        };
        let (status, _) = apply(&pool, "p", dir.path(), &unknown).await.unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn decision_append_composes_the_dated_block() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        apply(&pool, "p", dir.path(), &decision("")).await.unwrap();
        let text = std::fs::read_to_string(dir.path().join("decisions.md")).unwrap();
        for part in [
            "- Date: 20",
            "- Decision: pick sqlite",
            "- Why: simple",
            "- Consequence: none",
            "- Revisit conditions: never",
        ] {
            assert!(text.contains(part), "{part} missing from {text}");
        }
    }

    #[tokio::test]
    async fn memory_append_without_a_project_run_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let args = ContextArgs {
            worktree: None,
            op: memory("storage", "uses sqlite"),
        };
        let (status, _) = call(&pool, Some(dir.path()), Caller::Run(4242), &args)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM context_entries")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
    }

    #[tokio::test]
    async fn memory_append_rejects_a_body_with_a_newline() {
        let pool = crate::testdb::fresh_pool().await;
        let args = ContextArgs {
            worktree: None,
            op: memory("storage", "one\ntwo"),
        };
        let (status, message) = call(&pool, None, Caller::Run(1), &args).await.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("body"), "{message}");
    }

    #[tokio::test]
    async fn decision_append_rejects_a_field_with_a_newline() {
        let pool = crate::testdb::fresh_pool().await;
        for field in ["decision", "why", "consequence", "revisit"] {
            let mut op = decision("");
            if let Op::DecisionAppend {
                decision,
                why,
                consequence,
                revisit,
                ..
            } = &mut op
            {
                let slot = match field {
                    "decision" => decision,
                    "why" => why,
                    "consequence" => consequence,
                    _ => revisit,
                };
                *slot = "a\r\nb".to_owned();
            }
            let args = ContextArgs { worktree: None, op };
            let (status, message) = call(&pool, None, Caller::Run(1), &args).await.unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
            assert!(message.contains(field), "{message}");
        }
    }
}
