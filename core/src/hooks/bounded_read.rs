//! The size rule for `Read` in a tree node run: a long file is read by range, never whole.
//!
//! Only a run that belongs to a work node is held to it. Asked by the node gate after a call has
//! been allowed, so a file the run may not read is never opened here.

use std::io::BufRead;

use super::*;

/// The longest file a node run may `Read` without `offset` or `limit`.
pub(super) const MAX_UNBOUNDED_READ_LINES: usize = 400;

/// Extensions `Read` does not page by line.
const NOT_LINE_COUNTED: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "pdf", "ipynb"];

/// Why this `Read` is refused, or `None` when it may go ahead. A file that cannot be counted, or a
/// lookup that fails, refuses nothing: the rule saves context and guards nothing.
pub(super) async fn unbounded_read_refusal(
    state: &AppState,
    run_id: i64,
    tool_input: &Value,
    cwd: Option<&str>,
) -> Option<String> {
    let bounded = ["offset", "limit", "pages"]
        .iter()
        .any(|key| tool_input.get(key).is_some_and(|value| !value.is_null()));
    if bounded {
        return None;
    }
    let path = Path::new(tool_input.get("file_path")?.as_str()?);
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if NOT_LINE_COUNTED
        .iter()
        .any(|skipped| skipped.eq_ignore_ascii_case(extension))
    {
        return None;
    }
    if !is_node_run(state, run_id).await {
        return None;
    }
    let path = match cwd {
        Some(cwd) if path.is_relative() => Path::new(cwd).join(path),
        _ => path.to_path_buf(),
    };
    let lines = tokio::task::spawn_blocking(move || count_lines(&path))
        .await
        .ok()??;
    (lines > MAX_UNBOUNDED_READ_LINES).then(|| {
        format!(
            "this file has {lines} lines and a node run reads at most {MAX_UNBOUNDED_READ_LINES} \
             without a range: Grep it for what you need first, then Read with offset and limit"
        )
    })
}

async fn is_node_run(state: &AppState, run_id: i64) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM work_node_runs WHERE run_id = ?) \
         OR EXISTS(SELECT 1 FROM work_nodes WHERE run_id = ?)",
    )
    .bind(run_id)
    .bind(run_id.to_string())
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false)
}

/// The lines of a regular file, a last one without a newline included.
fn count_lines(path: &Path) -> Option<usize> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let (mut lines, mut last) = (0, b'\n');
    loop {
        let chunk = reader.fill_buf().ok()?;
        let Some(&end) = chunk.last() else {
            break;
        };
        lines += chunk.iter().filter(|&&byte| byte == b'\n').count();
        last = end;
        let read = chunk.len();
        reader.consume(read);
    }
    Some(lines + usize::from(last != b'\n'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A worktree run in flight, rooted at `cwd`.
    async fn in_flight_run(state: &AppState, cwd: &Path) -> i64 {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, project_id, cwd, created_at)
             VALUES ('x', 'running', 'worktree', 'proj-1', ?, '2026-12-28T00:00:00Z')",
        )
        .bind(cwd.to_string_lossy().into_owned())
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let task =
            tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(60)).await });
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());
        run_id
    }

    async fn make_node_run(state: &AppState, run_id: i64) {
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES ('n-read', ?)")
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    async fn gate_read(state: &AppState, run_id: i64, tool_input: Value) -> Decision {
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(NodeGateRequest {
                run_id,
                engine: "claude".to_owned(),
                tool_name: "Read".to_owned(),
                tool_input,
                cwd: None,
                session_id: None,
                agent_id: None,
                agent_type: None,
                subagent: false,
                mcp_only: false,
            }),
        )
        .await;
        answer.decision
    }

    fn file_of(dir: &Path, name: &str, lines: usize) -> String {
        let path = dir.join(name);
        std::fs::write(&path, "x\n".repeat(lines)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn a_node_run_is_refused_a_long_file_read_whole() {
        let state = nucleos_core::channels::testkit::state().await;
        let root = tempfile::TempDir::new().unwrap();
        let run_id = in_flight_run(&state, root.path()).await;
        make_node_run(&state, run_id).await;
        let long = file_of(root.path(), "long.rs", MAX_UNBOUNDED_READ_LINES + 1);
        let short = file_of(root.path(), "short.rs", MAX_UNBOUNDED_READ_LINES);
        let notebook = file_of(root.path(), "long.ipynb", MAX_UNBOUNDED_READ_LINES + 1);

        let refused = gate_read(&state, run_id, json!({"file_path": long})).await;
        assert_eq!(refused.decision, "deny");
        assert!(refused.reason.contains("401 lines"), "{}", refused.reason);
        for input in [
            json!({"file_path": long, "limit": 50}),
            json!({"file_path": long, "offset": 100}),
            json!({"file_path": short}),
            json!({"file_path": notebook}),
        ] {
            let answer = gate_read(&state, run_id, input.clone()).await;
            assert_eq!(answer.decision, "allow", "{input}: {}", answer.reason);
        }
    }

    #[tokio::test]
    async fn a_run_outside_a_tree_reads_a_long_file_whole() {
        let state = nucleos_core::channels::testkit::state().await;
        let root = tempfile::TempDir::new().unwrap();
        let run_id = in_flight_run(&state, root.path()).await;
        let long = file_of(root.path(), "long.rs", MAX_UNBOUNDED_READ_LINES + 1);

        let answer = gate_read(&state, run_id, json!({"file_path": long})).await;
        assert_eq!(answer.decision, "allow", "{}", answer.reason);
    }
}
