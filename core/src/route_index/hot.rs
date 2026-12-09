//! The six operations the supervisor prompt names verbatim.

use super::{ROUTES, authority_of};

#[derive(Clone, Debug)]
pub struct HotOp {
    pub name: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub example: serde_json::Value,
}

pub fn hot_ops() -> Vec<HotOp> {
    vec![
        HotOp {
            name: "create_run",
            method: "POST",
            path: "/runs",
            example: serde_json::json!({ "prompt": "Summarise the open TODOs in this project." }),
        },
        HotOp {
            name: "create_job",
            method: "POST",
            path: "/jobs",
            example: serde_json::json!({ "project_id": "<project id>", "prompt": "Fix the failing build." }),
        },
        HotOp {
            name: "message_run",
            method: "POST",
            path: "/runs/{id}/message",
            example: serde_json::json!({ "message": "Also update the changelog." }),
        },
        HotOp {
            name: "list_runs",
            method: "GET",
            path: "/runs",
            example: serde_json::json!({}),
        },
        HotOp {
            name: "approve_proposal",
            method: "POST",
            path: "/proposals/{id}/approve",
            example: serde_json::json!({}),
        },
        HotOp {
            name: "cancel_run",
            method: "POST",
            path: "/runs/{id}/cancel",
            example: serde_json::json!({}),
        },
    ]
}

/// Curated one-line purpose of each hot operation, by name.
fn curated_purpose(name: &str) -> &'static str {
    match name {
        "create_run" => "Start a run on a prompt.",
        "create_job" => "Start a job in a project.",
        "message_run" => "Send a mid-run message to a steerable run.",
        "list_runs" => "List recent runs.",
        "approve_proposal" => "Approve a pending proposal.",
        "cancel_run" => "Stop a running run.",
        _ => "",
    }
}

/// The exact request body of an index entry, as the prompt states it: the JSON schema when the
/// type derives one, the type name when it does not, and "none" for a route without a body.
fn body_text(entry: &super::RouteEntry) -> String {
    match entry.body {
        super::Body::None => "none".to_string(),
        super::Body::Schema(name) => match super::schema_of(name) {
            Some(schema) => format!("{name} {schema}"),
            None => name.to_string(),
        },
        super::Body::Shapeless(name) => name.to_string(),
    }
}

/// The prompt text built from the index entries plus each example: one line per operation with
/// its name, method, path, purpose, authority, exact body and an example body.
pub fn render_prompt_block() -> String {
    let mut out = String::new();
    for op in hot_ops() {
        out.push_str(&format!(
            "- {}: {} {} - {}",
            op.name,
            op.method,
            op.path,
            curated_purpose(op.name)
        ));
        if let Some(entry) = ROUTES
            .iter()
            .find(|e| e.method == op.method && e.path == op.path)
        {
            out.push_str(&format!(" (authority: {})", authority_of(entry).as_str()));
            out.push_str(&format!(" body: {}", body_text(entry)));
        }
        if op.method == "POST" {
            out.push_str(&format!(" example: {}", op.example));
        }
        out.push('\n');
    }
    out
}
